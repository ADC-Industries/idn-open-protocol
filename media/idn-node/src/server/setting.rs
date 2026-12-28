//! Changing the Node's settings.

use super::requests::Req;
use super::*;

/// The settings' one table: their names in each notation.
pub(super) mod table;

/// How many times a service restarted from the site is switched on again before it is given
/// up (over half a minute).
const RESTART_TRIES: usize = 5;

/// A change of settings checked, its slow parts done (the Argon2 hashes, the passphrase
/// stretched): put on a copy of the settings by [`apply_to`], the active ones and, for a
/// change made on this machine, its own (§N.43.1).
pub(crate) struct Prepared {
    c: Change,
    lan_hash: Option<Option<String>>,
    pin_hash: Option<Option<String>>,
    psk_new: Option<Option<[u8; 32]>>,
}

impl Prepared {
    /// `now`: the settings it goes on (whose PIN it is).
    pub(crate) fn new(mut c: Change, now: &Settings) -> io::Result<Prepared> {
        // The PIN held by the site: only the Site Manager changes it (§N.20).
        if !c.from_site
            && (c.panel_pin.is_some() || c.panel_pin_hash.is_some() || c.panel_site_only.is_some())
            && (now.panel_site_only || c.panel_site_only.is_some())
        {
            return Err(
                Code::SiteLocked.io("the simple-mode PIN is set by the site's Site Manager")
            );
        }
        let pin_hash = match (c.panel_pin.take(), c.panel_pin_hash.take()) {
            (Some(Some(p)), _) if !p.trim().is_empty() => {
                let p = p.trim();
                if !(4..=32).contains(&p.chars().count()) {
                    return Err(idn_common::err::invalid_input(
                        "the PIN: 4 to 32 characters",
                    ));
                }
                Some(Some(idn_web::hash_password(p)?))
            }
            (Some(_), _) => Some(None),
            (None, Some(h)) => Some(h.filter(|h| h.starts_with("$argon2"))),
            (None, None) => None,
        };
        // Argon2id takes a moment: before the lock. (The slow hashes made before the
        // settings are locked: every status waited behind them.)
        let lan_hash = match (c.lan_password.take(), c.lan_password_hash.take()) {
            (Some(Some(p)), _) if !p.is_empty() => {
                // The one minimum for a new password; a
                // hash already set keeps working.
                idn_web::PasswordGate::check_password_rules(&p)
                    .map_err(idn_common::err::invalid_input)?;
                Some(Some(idn_web::hash_password(&p)?))
            }
            (Some(_), _) => Some(None),
            (None, Some(h)) => Some(h.filter(|h| h.starts_with("$argon2"))),
            (None, None) => None,
        };
        let psk_new = match c.passphrase.take() {
            Some(v) => Some(match v.filter(|v| !v.is_empty()) {
                Some(p) => {
                    idn_open_protocol::secure::check_passphrase(&p)?;
                    Some(SiteKey::psk(&p)?)
                }
                None => None,
            }),
            None => None,
        };
        Ok(Prepared {
            c,
            lan_hash,
            pin_hash,
            psk_new,
        })
    }

    /// The Site Manager's settings-message attributes this change sets: the active site's
    /// pushed values for them give way to it (§N.43.1). The settings' table names them.
    fn keys(&self) -> Vec<String> {
        let c = &self.c;
        let mut k = table::pushed_keys(self);
        // A service switched here: the site's word on that service only (kept per service).
        for (id, _) in c.service.iter().chain(c.service_auto.iter()) {
            k.push(super::sites::pushed_service_key(id));
        }
        k
    }
}

/// What [`NodeCore::commit`] does besides what the change of the settings calls for.
#[derive(Default)]
pub(super) struct Commit<'a> {
    /// The membership already runs on the new settings (a site being asked approved this
    /// machine): not restarted, which would drop the connection just approved.
    pub member_runs: bool,
    /// A slot deleted once the settings are saved (the site this machine ran, left).
    pub drop: Option<String>,
    /// A slot let go once the settings are saved, if its join never finished (the site
    /// switched away from).
    pub let_go: Option<String>,
    /// Done once the settings are saved, while the membership is still the old one
    /// (leaving: the site told).
    pub saved: Option<&'a dyn Fn()>,
}

/// Puts a prepared change on `s` (a copy: kept only if all of it is good). True when it
/// leaves the site this machine runs (its Site Manager switched off).
pub(crate) fn apply_to(s: &mut Settings, p: &Prepared) -> io::Result<bool> {
    let c = &p.c;
    let before = s.clone();
    let mut leaving_own = false;
    let edit = |what: &str, r: Result<(), String>| -> io::Result<()> {
        r.map_err(|e| idn_common::err::invalid_input(format!("{what}{e}")))
    };
    for (k, v) in &c.video {
        edit("", s.video.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.audio {
        edit("", s.audio.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.capture {
        edit("", s.capture.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.sitelink {
        edit("", s.sitelink.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.aes67 {
        edit("", s.aes67.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.listen {
        edit("", s.listen.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.data {
        edit("", s.data.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.omt {
        edit("", s.omt.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.captions {
        edit("", s.captions.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.netaudio {
        edit("", s.netaudio.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.routers {
        edit("", s.routers.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.apps {
        edit("", s.apps.set(k, v).map_err(|e| e.to_string()))?;
    }
    for (k, v) in &c.sites {
        edit("", s.sites.set(k, v))?;
    }
    for (k, v) in &c.sitemanager {
        // The Site Manager's password goes to its folder (`set`), not the settings.
        if k != "password" {
            edit("", s.sitemanager.set(k, v).map_err(|e| e.to_string()))?;
        }
    }
    if let Some(n) = c.name.as_ref().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        s.name = n.to_owned();
        s.name_set = true;
    }
    if let Some(h) = &p.lan_hash {
        s.lan_password = h.clone();
    }
    if let Some(h) = &p.pin_hash {
        s.panel_pin = h.clone();
    }
    if let Some(v) = c.panel_site_only {
        s.panel_site_only = v;
    }
    if let Some(v) = c.site_lock {
        s.site_lock = v;
    }
    if let Some(v) = &c.services_off {
        s.services_off = ServicesOff::parse(v);
    }
    if let Some(a) = c.auto_site {
        s.auto_site = a;
    }
    if let Some(v) = &c.server {
        s.server = v
            .as_ref()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
    }
    // Leaving the site this machine runs (its server its own Site Manager, §N.11.7) for
    // another or none: that site's credentials let go and its Site Manager off (kept, the
    // other site was never joined, its CA not the pinned one, and the old site went on
    // announcing itself).
    if s.server != before.server
        && before.server.as_deref() == Some(super::site_here::OWN_SERVER)
        && before.sitemanager.on
        && c.sitemanager.is_empty()
    {
        s.sitemanager.on = false;
        leaving_own = true;
    }
    if let Some(v) = &c.interface {
        let v = v
            .as_ref()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        if let Some(a) = &v
            && a.parse::<std::net::Ipv4Addr>().is_err()
        {
            return Err(idn_common::err::invalid_input(format!(
                "interface {a:?}: give an IPv4 address of this machine"
            )));
        }
        s.interface = v;
    }
    if let Some(k) = p.psk_new {
        s.psk = k;
    }
    if let Some(r) = c.require {
        s.require = r;
    }
    // Whether a service starts by itself: the microphone's and speaker's own switch, the
    // switcher's, mixer's and display service's autostart, else the switched-off list.
    let set_auto = |s: &mut Settings, id: &str, on: bool| -> io::Result<()> {
        match id {
            "mic" => s.audio.mic = on,
            "speaker" => s.audio.speaker = on,
            "switcher" => s.apps.switcher = on,
            "mixer" => s.apps.mixer = on,
            "display" => s.apps.display = on,
            _ if s.services().iter().any(|x| x.id == id) => {
                if on {
                    s.services_off.0.remove(id);
                } else {
                    s.services_off.0.insert(id.to_owned());
                }
            }
            _ => {
                return Err(no_service(id));
            }
        }
        Ok(())
    };
    if let Some((id, on)) = &c.service {
        set_auto(s, id, *on)?;
        s.services_now.0.remove(id);
    }
    if let Some((id, on)) = &c.service_auto {
        set_auto(s, id, *on)?;
    }
    if let Some((id, on)) = &c.service_now {
        if !s.services().iter().any(|x| x.id == *id) {
            return Err(no_service(id));
        }
        s.services_now.0.insert(id.clone(), *on);
    }
    if let Some(v) = c.keep_awake {
        s.keep_awake = v;
    }
    // A service taken out of the settings is forgotten switched off too.
    let ids: std::collections::BTreeSet<String> = s.services().into_iter().map(|x| x.id).collect();
    s.services_off.0.retain(|id| ids.contains(id));
    s.services_now.0.retain(|id, _| ids.contains(id));
    if let Some(v) = c.clock {
        s.clock.on = v;
    }
    if let Some(v) = c.clock_domain {
        s.clock.domain = v;
    }
    if let Some(v) = c.clock_protocol {
        s.clock.protocol = v;
    }
    if let Some(v) = c.clock_priority {
        s.clock.priority1 = v;
    }
    if let Some(v) = &c.clock_leader {
        s.clock.leaders = v.clone();
        s.clock.leaders_unread = None;
    }
    if let Some(v) = c.audio_rate {
        s.audio_rate = v;
    }
    if let Some(v) = c.approve_programs {
        s.approve_programs = v;
    }
    if let Some(v) = c.link_requests {
        s.link_requests = v;
    }
    if let Some((action, path, app)) = &c.program {
        // Kept one a line, `action TAB path TAB name`: a line break or tab in either would
        // add a rule of its own after a restart (a program waiting for approval named
        // itself so).
        if path.chars().chain(app.chars()).any(char::is_control) {
            return Err(idn_common::err::invalid_input(
                "program: no control characters in its path or name",
            ));
        }
        // The program's rule however its path is written, as the approval finds it
        // (Windows: any letter case): an old allow kept ahead of a new block still decided
        s.programs.retain(|r| !same_path(&r.path, path));
        match action.as_str() {
            "allow" | "block" => s.programs.push(ProgramRule {
                path: path.clone(),
                allow: action == "allow",
                app: app.clone(),
            }),
            "forget" => {}
            other => {
                return Err(idn_common::err::invalid_input(format!(
                    "program: {other:?}: allow, block or forget"
                )));
            }
        }
    }
    Ok(leaving_own)
}

// A Site Manager's settings message (§N.11.2) as a change of settings, read by the
// settings' table.
pub(crate) use table::change_from_message;

impl NodeCore {
    /// Changes settings (§N.4.2). Restarts the membership when the name, server, active
    /// site or passphrase changed. A server set switches to
    /// the remembered site there, or starts joining a new one with the active site kept
    /// remembered (§N.43.2).
    pub fn set(&self, c: Change) -> io::Result<()> {
        let _one_at_a_time = self.changing.lock_ok();
        self.set_held(c)
    }

    /// [`Self::set`] with `changing` held by the caller (a site's message, checked to be
    /// from the active membership under the same hold).
    pub(in crate::server) fn set_held(&self, mut c: Change) -> io::Result<()> {
        self.settings_known()?;
        // Locked by the site (N4, idn-site-manager.md §SM.3): changes come from the Site Manager only, and the
        // lock itself too.
        if !c.from_site && (c.site_lock.is_some() || self.site_locked()) {
            return Err(locked());
        }
        let before = self.settings();
        // The machine's own settings, which a change made here goes into too: not readable
        // now, nothing is changed. (The change was saved over none.)
        let own_now = if c.from_site {
            None
        } else {
            Some(self.own_settings()?)
        };
        // The Site Manager's password, written to its folder once the rest is good.
        let sitemanager_password = c
            .sitemanager
            .iter()
            .find(|(k, _)| k == "password")
            .map(|(_, v)| v.clone());
        let sitemanager_hash = match &sitemanager_password {
            // (The one minimum for a new password.)
            Some(p) => {
                idn_web::check_password_rules(p).map_err(|e| {
                    idn_common::err::invalid_input(format!("the Site Manager's password: {e}"))
                })?;
                Some(idn_web::hash_password(p)?)
            }
            None => None,
        };
        let from_site = c.from_site;
        // The services this change switches: counted once it is made (a restart's "on
        // again" skipped for any change, of any service or refused, left the restarted one
        // off for good).
        let switched: Vec<String> = [&c.service, &c.service_auto, &c.service_now]
            .into_iter()
            .filter_map(|x| x.as_ref().map(|(id, _)| id.clone()))
            .collect();
        // A new server: the base it goes on is that site's (remembered) or a new slot's.
        let server = if from_site { None } else { c.server.take() };
        let sitemanager_given = !c.sitemanager.is_empty();
        let p = Prepared::new(c, &before)?;
        let (mut base, made_slot) = match server {
            Some(v)
                if v.as_deref().map(str::trim).filter(|v| !v.is_empty())
                    != before.server.as_deref() =>
            {
                self.settings_for_server(&before, v)?
            }
            _ => (before.clone(), None),
        };
        // A change that fails from here: the slot just made for it goes (it stayed listed
        // as an unjoined site for good). Only that one: a slot made at
        // the same moment by the site search or a site here isn't this change's.
        let undo_slots = |e: io::Error| {
            if let Some(slot) = &made_slot {
                self.drop_slot(slot);
            }
            e
        };
        apply_to(&mut base, &p).map_err(undo_slots)?;
        // Leaving the site this machine runs (its server its own Site Manager, §N.11.7) for
        // another or none: that site's membership let go and its Site Manager off. (Judged
        // here: `apply_to` no longer sees the server change, taken out above, so this never
        // ran.)
        let leaving_own = base.server != before.server
            && before.server.as_deref() == Some(super::site_here::OWN_SERVER)
            && before.sitemanager.on
            && !sitemanager_given;
        if leaving_own {
            base.sitemanager.on = false;
        }
        let s = base;
        // The hosting program runs this machine's Site Manager: no second one on its ports,
        // and no password of another written where its folder may be.
        if (sitemanager_hash.is_some() || (s.sitemanager.on && !before.sitemanager.on))
            && self.has_hosted_site_manager()
        {
            return Err(undo_slots(super::site_here::hosted_already()));
        }
        // Its folder, and the password in it, before the save: failing after it left a
        // site running with none, and the panel's retry skipped making it.
        if s.sitemanager.on || sitemanager_hash.is_some() {
            let dir = self.make_site_manager_dir().map_err(undo_slots)?;
            if let Some(h) = &sitemanager_hash {
                idn_common::fsutil::write_private(
                    &dir.join(idn_web::SITE_PASSWORD_FILE),
                    h.as_bytes(),
                )
                .map_err(undo_slots)?;
            }
        }
        // The machine's own settings (§N.43.1): a change made here is its own too, and the
        // active site's pushed values for it give way. (One from the site is the site's.)
        // Both as they were kept, to put back if the save below fails (the change said
        // to have failed took effect at the next site switch).
        let mut own_before = None;
        let mut pushed_before = None;
        if let Some(mut own) = own_now {
            own_before = Some(own.clone());
            let mut p_own = p;
            // (Not the site's: its server and passphrase stay in its record.)
            if s.site.is_some() {
                p_own.psk_new = None;
            }
            match apply_to(&mut own, &p_own) {
                Ok(_) => {
                    if leaving_own {
                        own.sitemanager.on = false;
                    }
                    // (Not kept there, the change is refused: it was answered as made, and
                    // gone at the next switch of sites.)
                    self.save_own(&own).map_err(undo_slots)?;
                }
                Err(e) => self.log(&format!("settings: the machine's own: {e}")),
            }
            if before.site.is_some() && before.site == s.site {
                pushed_before = self.drop_pushed(&p_own.keys());
            }
        }
        // (Judged before the settings go into the commit.)
        let other_site = !from_site && s.site != before.site;
        let (drop, let_go) = if leaving_own {
            // That site's membership goes with its Site Manager switched off.
            (before.site.clone(), None)
        } else if s.site != before.site {
            // The slot left, if a join there never finished.
            (None, before.site.clone())
        } else {
            (None, None)
        };
        self.commit(
            &before,
            s,
            Commit {
                drop,
                let_go,
                ..Default::default()
            },
        )
        .map_err(|e| {
            if let Some(own) = &own_before {
                self.put_back_own(own);
            }
            if let Some((slot, r)) = &pushed_before {
                self.save_record(slot, r);
            }
            undo_slots(e)
        })?;
        // Another site chosen by its address (or none): a token join still waiting to be
        // admitted ends, as at a switch by hand. (It took the machine out of the site chosen
        // since, once it was let in.)
        if other_site {
            self.cancel_waiting_join();
        }
        {
            let mut n = self.service_changes.lock_ok();
            for id in switched {
                *n.entry(id).or_default() += 1;
            }
        }
        self.log("settings changed");
        Ok(())
    }

    /// `s` saved in `node.toml`, then in force, `changing` held: a save that fails changes
    /// nothing. Whoever reads the settings meanwhile has those before, at once. (They were
    /// saved with the settings locked: on a busy disk every request, the report to the site
    /// and the panel waited for it.) Another site's routes come in force with it.
    pub(super) fn put_settings(&self, s: &Settings) -> io::Result<()> {
        if s.site == self.settings().site {
            self.save_settings(s)
        } else {
            self.with_its_routes(|| self.save_settings(s))
        }
    }

    /// [`Self::put_settings`] without the routes.
    fn save_settings(&self, s: &Settings) -> io::Result<()> {
        let _saving = self.saving_settings.lock_ok();
        if self.stop.load(Ordering::Relaxed) {
            return Err(Code::NotRunning.io("the Node is stopping: nothing was changed"));
        }
        s.save(&self.dir.join(SETTINGS_FILE))?;
        *self.settings.lock_ok() = s.clone();
        Ok(())
    }

    /// Puts new settings in place, `changing` held: `node.toml` saved, the settings held swapped
    /// ([`Self::put_settings`], another site's routes with them); then what the difference from `before` calls for, the same way
    /// for every change (four copies of this went their own ways): a site being asked ends once a
    /// site or server is set or the search is off; the membership restarts when the name, server,
    /// active site or passphrase changed (or the site being asked ended); then the slots left go;
    /// the media library, the site clock when its settings, the interface or hosting the server
    /// changed; and the programs told. A save that fails changes nothing (what the caller made for the change is its own to undo).
    pub(super) fn commit(
        &self,
        before: &Settings,
        s: Settings,
        opts: Commit<'_>,
    ) -> io::Result<()> {
        self.settings_known()?;
        self.put_settings(&s)?;
        if let Some(f) = opts.saved {
            f();
        }
        // A site being asked to join isn't any more once a site or an address is set, or
        // the search is off ("Not now"). Taken before the membership restarts, which would
        // otherwise ask it again.
        let trial = if s.site.is_some() || s.server.is_some() || !self.auto_site_on(&s) {
            self.trial_site.lock_ok().take()
        } else {
            None
        };
        let site_changed = s.site != before.site;
        if site_changed {
            self.site_known();
        }
        let restart = s.name != before.name
            || s.server != before.server
            || site_changed
            || s.psk != before.psk
            || trial.is_some();
        if restart && !opts.member_runs {
            self.rebuild_member();
        }
        // (The membership first: the one that ran in a slot may write a last file there as
        // it ends.) The site being asked keeps its slot if that is now the active site's,
        // or its site approved meanwhile.
        if let Some(slot) = trial.and_then(|t| t.slot)
            && s.site.as_deref() != Some(slot.as_str())
        {
            self.let_go_unjoined(Some(&slot));
        }
        if let Some(slot) = &opts.drop {
            self.drop_slot(slot);
        }
        if opts.let_go.is_some() {
            self.let_go_unjoined(opts.let_go.as_deref());
        }
        self.apply_library();
        if s.clock != before.clock
            || s.interface != before.interface
            || hosts_server(&s) != hosts_server(before)
        {
            self.restart_clock();
            let _ = self.events.send(self.clock_element().to_xml());
        }
        let _ = self.events.send(self.identity().to_xml());
        Ok(())
    }

    /// The site's commands (`idn_open_protocol::node::command`), one handler whichever way
    /// they come (the trust connection's `idn_node_set`, the link's items through
    /// `idn_link`'s `SiteStore::run_command`): its name on
    /// every screen the display service drives for the seconds asked, a service restarted,
    /// or (asked on the trust connection) its logs as `<log>` elements (§N.16).
    pub(crate) fn do_command(
        self: &Arc<Self>,
        c: &idn_open_protocol::node::command::Command,
    ) -> Result<Vec<Element>, Refusal> {
        use idn_open_protocol::node::command::Command;
        match c {
            Command::Identify { seconds } => {
                let secs = *seconds;
                std::thread::spawn(move || idn_common::screens::identify(secs));
                Ok(Vec::new())
            }
            Command::Restart { service } => self.restart_service(service).map(|()| Vec::new()),
            Command::Logs => Ok(self.log_snapshot()),
        }
    }

    /// A service restarted from the site: off, then on, a second later.
    fn restart_service(self: &Arc<Self>, id: &str) -> Result<(), Refusal> {
        let id = id.to_owned();
        // Only one that runs (a restart switched on a service that was off).
        match self.settings().services().into_iter().find(|x| x.id == id) {
            None => return Err(no_service(&id).into()),
            Some(x) if !x.on => {
                return Err(Code::NotRunning.why(format!("{id} isn't on: nothing to restart")));
            }
            Some(_) => {}
        }
        // (From the site: a machine the site locked takes it too.)
        self.set(super::Change {
            service_now: Some((id.clone(), false)),
            from_site: true,
            ..Default::default()
        })?;
        // (On again unless this service was switched meanwhile: someone switched it off,
        // or restarted it again. Another service's change is not this one's.)
        let changes = |me: &NodeCore, id: &str| me.service_changes.lock_ok().get(id).copied();
        let at = changes(self, &id);
        // (A change that fails is tried again: the service stayed off, with no word of it.)
        let me = self.clone();
        std::thread::spawn(move || {
            let mut waits = idn_common::backoff::Backoff::new(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(30),
            );
            let mut why = String::new();
            for _ in 0..RESTART_TRIES {
                std::thread::sleep(waits.next());
                if changes(&me, &id) != at || me.stop.load(Ordering::Relaxed) {
                    return;
                }
                match me.set(super::Change {
                    service_now: Some((id.clone(), true)),
                    from_site: true,
                    ..Default::default()
                }) {
                    Ok(()) => return,
                    Err(e) => why = e.to_string(),
                }
            }
            me.log(&format!(
                "{id}: a restart couldn't switch it on again: {why}"
            ));
        });
        Ok(())
    }

    /// Settings from the Site Manager (§N.11.2), applied as if set here.
    /// A Site Manager's message (§N.12), as it came on `from`'s connection.
    pub(super) fn apply_node_set(
        self: &Arc<Self>,
        m: &Element,
        from: &Arc<idn_open_protocol::trust::Enrollment>,
    ) -> Element {
        let mut reply =
            Element::new("idn_node_set_result").with_attr("id", m.attr("id").unwrap_or("0"));
        // A value the settings' table refuses (the clock's protocol, the rate).
        if let Err(e) = table::refused(m) {
            return no(reply, e);
        }
        // Only the active site's, whatever it asks: one switched away from has no say here
        // (its commands and update offers were still taken).
        if self.enrollment().is_none_or(|e| !Arc::ptr_eq(&e, from)) {
            return no(reply, other_site());
        }
        // A command from the site (a client's Site page: identify, restart a service, the
        // logs; `idn_open_protocol::node::command`): the one handler, as over the link.
        if let Some(c) = idn_open_protocol::node::command::Command::from_node_set(m) {
            return match self.do_command(&c) {
                Ok(logs) => logs
                    .into_iter()
                    .fold(reply.with_attr("ok", "true"), Element::with_child),
                Err(e) => no(reply, e),
            };
        }
        // The site's newest release for this machine, asked for (§N.42; empty: none).
        if let Some(v) = m.attr("update_available") {
            self.take_update_available(v);
            return reply.with_attr("ok", "true");
        }
        // The site's settings for this machine over the trust connection (§N.45): taken
        // as the link's are (one push, two ways: idn-site-manager.md §SM.5.3).
        if let Some(v) = m.attr(super::sites::SITE_SETTINGS) {
            return match serde_json::from_str::<serde_json::Value>(v) {
                Ok(cfg) if cfg.is_object() => {
                    if self.take_site_settings(cfg) {
                        reply.with_attr("ok", "true")
                    } else {
                        no(reply, no_modules())
                    }
                }
                _ => no(reply, "site_settings: a JSON object"),
            };
        }
        // An update, or back to the programs before it (idn-site-manager.md §SM.9).
        if let Some(u) = m.children_named("update").next() {
            return match self.take_update(u) {
                Ok(()) => reply.with_attr("ok", "true"),
                Err(e) => no(reply, e),
            };
        }
        if m.children_named("rollback").next().is_some() {
            // Not while one downloads or installs, on either path: it went on and installed
            // after the rollback. Rolled back once it is in.
            let _busy = match idn_open_protocol::update::take_busy(&self.dir) {
                Ok(b) => b,
                Err(_) => {
                    return no(
                        reply,
                        Code::Busy.why(
                            "an update is downloading or installing: roll back once it is done",
                        ),
                    );
                }
            };
            crate::update::forget_fetching(&self.dir);
            return match crate::update::rollback(&self.dir, self.service) {
                Ok(()) => reply.with_attr("ok", "true"),
                Err(e) => no(reply, e),
            };
        }
        // A change to the network's devices (roadmap R.32 stage 1b): done here, answered
        // with what the device said.
        if let Some(d) = m.children_named("netaudio_do").next() {
            // The pool (R.32 stage 1c): its answer carries the channel and source too.
            if d.attr("op").is_some_and(|o| o.starts_with("pool_")) {
                return match self.netaudio_pool(d) {
                    Ok(attrs) => {
                        let mut r = reply.with_attr("ok", "true");
                        for (k, v) in attrs {
                            r = r.with_attr(&k, &v);
                        }
                        r
                    }
                    Err(e) => no(reply, e),
                };
            }
            // A device's settings read (R.32 stage 2): what it has and offers.
            if d.attr("op") == Some("read_settings") {
                return match self.netaudio_read_settings(d) {
                    Ok(attrs) => {
                        let mut r = reply.with_attr("ok", "true");
                        for (k, v) in attrs {
                            r = r.with_attr(&k, &v);
                        }
                        r
                    }
                    Err(e) => no(reply, e),
                };
            }
            return match self.netaudio_do(d) {
                Ok(said) => reply.with_attr("ok", "true").with_attr("did", &said),
                Err(e) => no(reply, e),
            };
        }
        // The Site Manager's matrix asks for this machine's levels (idn-routing.md §A.15).
        if m.children_named("levels").next().is_some() {
            return reply
                .with_attr("ok", "true")
                .with_child(self.levels_element());
        }
        // Route changes ride in the same message (idn-routing.md §A.4): the whole message
        // read and checked first, the settings tried on a copy (what a Node may refuse),
        // then put in, then the routes and latencies together (one save) and the floors.
        // What can still fail after the settings are in is a save of `routes.xml`: the
        // answer then says the settings were applied (it said only "failed" with them in
        // force and kept).
        let parsed = (|| -> io::Result<_> {
            let routes: Vec<RouteChange> = m
                .children_named("route")
                .map(RouteChange::parse)
                .collect::<io::Result<_>>()?;
            let latencies = m
                .children_named("receiver_latency")
                .map(|l| {
                    let r = l.attr("receiver").unwrap_or("").to_owned();
                    if r.trim().is_empty() {
                        return Err(idn_common::err::invalid_input("latency: no receiver"));
                    }
                    Ok((r, receiver_latency(l)?))
                })
                .collect::<io::Result<Vec<_>>>()?;
            Ok((routes, latencies))
        })();
        let settings = m.attrs.iter().any(|(k, _)| k != "id");
        let r = parsed.and_then(|(routes, latencies)| {
            // Only from the active site, checked and applied under one hold of `changing`:
            // a message from a site switched away from while it waited was applied to the
            // new one, and its values kept as the new site's pushed ones.
            let _one_at_a_time = self.changing.lock_ok();
            if self.enrollment().is_none_or(|e| !Arc::ptr_eq(&e, from)) {
                return Err(other_site().into());
            }
            let mut kept = Ok(());
            if settings {
                let c = change_from_message(m);
                // (On a copy first: a value refused here leaves everything as it was.)
                let mut trial = self.settings();
                let p = Prepared::new(c.clone(), &trial)?;
                apply_to(&mut trial, &p)?;
                self.set_held(c)?;
                kept = self.keep_pushed(m);
            }
            // Receivers' latencies (idn-routing.md §A.12) with the routes: `ms` empty
            // clears one.
            if let Err(e) = self.put_routes(self.settings().site.as_deref(), &routes, &latencies) {
                return Err(if settings {
                    let kind = e.kind();
                    let why = Refusal::from(e).said(|e| {
                        format!("the settings were applied; the routes and latencies not: {e}")
                    });
                    io::Error::new(kind, why)
                } else {
                    e
                });
            }
            // Receivers' sync-group floors (§A.14): `ms` empty clears one.
            for f in m.children_named("receiver_floor") {
                self.set_receiver_floor(
                    f.attr("receiver").unwrap_or(""),
                    f.attr("ms").and_then(|v| v.parse().ok()),
                );
            }
            // Displays' sync groups' floors (idn-extensions.md §E.14), likewise.
            for f in m.children_named("sync_floor") {
                self.set_sync_floor(
                    f.attr("group").unwrap_or(""),
                    f.attr("ms").and_then(|v| v.parse().ok()),
                );
            }
            kept
        });
        match r {
            Ok(()) => {
                self.log("settings changed by the Site Manager");
                reply = reply.with_attr("ok", "true");
            }
            Err(e) => {
                reply = no(reply, e);
            }
        }
        reply
    }

    /// The site's settings sent over the link to a Node with no trust connection
    /// (`idn.node_set`): taken as [`Self::apply_node_set`] takes them, settings only (the
    /// site's other changes have their own link items). `slot`: the slot whose site's
    /// link it came on. The link follows the active slot, but a message that came on the
    /// link of a site switched away from (still running, or queued for the modules) is
    /// that site's: not applied, as on the trust connection.
    pub(crate) fn apply_link_node_set(self: &Arc<Self>, m: &Element, slot: &str) -> Element {
        let reply =
            || Element::new("idn_node_set_result").with_attr("id", m.attr("id").unwrap_or("0"));
        let ok = || reply().with_attr("ok", "true");
        if m.name != "idn_node_set" {
            return no(reply(), "not an idn_node_set");
        }
        if !m.children.is_empty() {
            return no(reply(), "over the link, settings only");
        }
        if let Err(e) = table::refused(m) {
            return no(reply(), e);
        }
        let switched = || self.settings().site.as_deref() != Some(slot);
        if let Some(v) = m.attr("update_available") {
            if switched() {
                return no(reply(), other_site());
            }
            self.take_update_available(v);
            return ok();
        }
        if let Some(v) = m.attr(super::sites::SITE_SETTINGS) {
            if switched() {
                return no(reply(), other_site());
            }
            return match serde_json::from_str::<serde_json::Value>(v) {
                Ok(cfg) if cfg.is_object() => {
                    if self.take_site_settings(cfg) {
                        ok()
                    } else {
                        no(reply(), no_modules())
                    }
                }
                _ => no(reply(), "site_settings: a JSON object"),
            };
        }
        if !m.attrs.iter().any(|(k, _)| k != "id") {
            return ok();
        }
        let r = (|| -> io::Result<()> {
            // Checked and applied under one hold of `changing`: a switch in between
            // would keep the old site's values as the new one's pushed ones.
            let _one_at_a_time = self.changing.lock_ok();
            if switched() {
                return Err(other_site().into());
            }
            let c = change_from_message(m);
            // (On a copy first: a value refused here leaves everything as it was.)
            let mut trial = self.settings();
            let p = Prepared::new(c.clone(), &trial)?;
            apply_to(&mut trial, &p)?;
            self.set_held(c)?;
            self.keep_pushed(m)
        })();
        match r {
            Ok(()) => {
                self.log("settings changed by the Site Manager over the link");
                ok()
            }
            Err(e) => no(reply(), e),
        }
    }

    pub(super) fn req_set(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        // Who may use the Node (§N.8.1) is changed from the panel, or by root or an
        // elevated administrator: any program may run `idn-node set`, allowed as
        // the Node's own tool, so a pending one approved itself with it (deep bug
        // run 2026-11-09).
        // (While programs need approval, also the LAN password, the site and its
        // passphrase: with the LAN password set, a pending program logged in to the
        // LAN panel and turned approval off.)
        // (And the site's Site Manager: its password is the site administrator's.)
        // The settings' table says which (its gates).
        let approvals = table::needs_admin(m, || self.settings().approve_programs);
        if approvals && !self.clients.lock_ok().get(&cid).is_some_and(|c| c.admin) {
            return rq.error(
                Code::NotAllowed,
                "which programs may use the Node is set in the panel, or as root / an elevated administrator",
            );
        }
        if let Err(e) = table::refused(m) {
            return rq.refused(e);
        }
        let mut c = table::change_from_request(m);
        // A program rule carries the name the program gave.
        if let Some((_, path, app)) = &mut c.program {
            *app = self.app_of(path);
        }
        let r = self.set(c);
        match r {
            Ok(()) => rq.ok(),
            Err(e) => rq.refused(e),
        }
    }
}

/// The Site Manager's message refused: `why`, and its code beside it.
fn no(reply: Element, why: impl Into<Refusal>) -> Element {
    let why = why.into();
    reply
        .with_attr("ok", "false")
        .with_attr("error", &why.text)
        .with_attr("code", why.code.as_str())
}

/// A message of a site that isn't the active one any more.
fn other_site() -> Refusal {
    Code::Conflict.why("this machine's active site changed: not applied")
}

/// Settings for modules that don't run here.
fn no_modules() -> Refusal {
    Code::NotRunning.why("the Node's modules aren't running here")
}

/// A service these settings have none of.
fn no_service(id: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        Code::NotFound.why(format!("no service {id:?}")),
    )
}

/// The changes that take the settings from `now` to the Node's keys of document
/// `part` (§N.45): each key given set, the rest as they are; a value as it is now changes
/// nothing (the active site's pushed value for it stays the site's). The first change
/// holds every setting but the program rules; each rule added, changed or dropped is one
/// more.
pub(crate) fn changes_from_document(now: &Settings, part: &toml::Table) -> io::Result<Vec<Change>> {
    let file = now.to_document();
    let mut part: toml::Table = part
        .iter()
        .filter(|(k, _)| is_node_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // Not set this way: given as they are, they change nothing.
    for k in NODE_FIXED_KEYS {
        if let Some(v) = part.remove(k) {
            let empty = matches!(&v, toml::Value::String(x) if x.trim().is_empty());
            let same = match file.get(k) {
                Some(f) => *f == v || text_of(f).zip(text_of(&v)).is_some_and(|(a, b)| a == b),
                None => empty,
            };
            if !same {
                return Err(idn_common::err::invalid_input(match k {
                    "site" => "site: the active site is chosen with `idn-node sites`, not set",
                    "psk" => "psk: set the site's passphrase instead (`idn-node set passphrase=-`)",
                    "panel_port" | "lan_port" => {
                        "the panels' ports: the command line's (--panel-port, --lan-port), or the file's while the Node is stopped"
                    }
                    _ => "site_lock and panel_site_only are the Site Manager's",
                }));
            }
        }
    }
    let mut c = Change::default();
    // The LAN password and the PIN: the hash as kept (unchanged), another hash, or a new
    // one in clear (hashed as it is taken); empty: none.
    for k in ["lan_password", "panel_pin"] {
        let Some(v) = part.remove(k) else { continue };
        // (Taken as given, as the panels take them: a space is part of a password.)
        let v =
            text_of(&v).ok_or_else(|| idn_common::err::invalid_input(format!("{k}: a text")))?;
        let kept = if k == "lan_password" {
            &now.lan_password
        } else {
            &now.panel_pin
        };
        if Some(v.as_str()) == kept.as_deref() || (v.is_empty() && kept.is_none()) {
            continue;
        }
        let (clear, hash) = if v.is_empty() {
            (Some(None), None)
        } else if v.starts_with("$argon2") {
            (None, Some(Some(v)))
        } else {
            (Some(Some(v)), None)
        };
        if k == "lan_password" {
            (c.lan_password, c.lan_password_hash) = (clear, hash);
        } else {
            (c.panel_pin, c.panel_pin_hash) = (clear, hash);
        }
    }
    let want =
        Settings::read_over(now.clone(), &part, true).map_err(idn_common::err::invalid_input)?;
    // Every other setting that differs, as the settings' table reads the document.
    table::document_diff(now, &want, &mut c);
    // (A change with nothing in it isn't made: it would log and tell the programs.)
    let empty = format!("{:?}", Change::default());
    let mut out: Vec<Change> = Vec::new();
    if format!("{c:?}") != empty {
        out.push(c);
    }
    let rule = |action: &str, r: &ProgramRule| Change {
        program: Some((action.to_owned(), r.path.clone(), r.app.clone())),
        ..Default::default()
    };
    for r in &now.programs {
        if !want.programs.iter().any(|w| same_path(&w.path, &r.path)) {
            out.push(rule("forget", r));
        }
    }
    for w in &want.programs {
        if !now.programs.contains(w) {
            out.push(rule(if w.allow { "allow" } else { "block" }, w));
        }
    }
    Ok(out)
}

impl NodeCore {
    /// Puts the Node's keys of a settings document (`node.toml`, §N.45) in force as a
    /// change made on this machine (its own value, the active site's pushed one for it
    /// dropped): each key given set, the others as they are; a key not the Node's is left
    /// out. Checked whole first, on a copy, so nothing is taken when one is wrong; then
    /// taken as `idn-node set` takes it, restarting what changed.
    pub fn set_from_document(&self, part: &toml::Table) -> io::Result<()> {
        let now = self.settings();
        let changes = changes_from_document(&now, part)?;
        if changes.is_empty() {
            return Ok(());
        }
        if self.site_locked() {
            return Err(locked());
        }
        for c in tried(now, changes)? {
            self.set(c)?;
        }
        Ok(())
    }
}

/// `changes` tried in turn on a copy of `now` (one refused: its error), each as it is to
/// be made then: a new LAN password or PIN given in clear as the hash just made, not
/// hashed with Argon2 again when it is made.
fn tried(now: Settings, changes: Vec<Change>) -> io::Result<Vec<Change>> {
    let mut trial = now;
    let mut out = Vec::with_capacity(changes.len());
    for mut c in changes {
        let p = Prepared::new(c.clone(), &trial)?;
        apply_to(&mut trial, &p)?;
        if p.lan_hash.is_some() {
            (c.lan_password, c.lan_password_hash) = (None, p.lan_hash.clone());
        }
        if p.pin_hash.is_some() {
            (c.panel_pin, c.panel_pin_hash) = (None, p.pin_hash.clone());
        }
        out.push(c);
    }
    Ok(out)
}

#[cfg(test)]
mod lan_password_tests {
    use super::*;

    #[test]
    fn a_new_lan_password_meets_the_one_minimum() {
        let now = Settings::defaults();
        let with = |p: &str| Change {
            lan_password: Some(Some(p.to_owned())),
            ..Default::default()
        };
        let e = Prepared::new(with("door"), &now).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(Prepared::new(with("eight888"), &now).is_ok());
        // Empty: turned off, as before.
        assert!(Prepared::new(with(""), &now).is_ok());
        // A hash already made (an older, shorter password's) is still taken.
        let old = idn_web::hash_password("door").unwrap();
        let c = Change {
            lan_password_hash: Some(Some(old)),
            ..Default::default()
        };
        assert!(Prepared::new(c, &now).is_ok());
    }

    /// A document's new LAN password and PIN, tried first, are made with the hashes the
    /// try made (each was hashed twice); one too short still refused.
    #[test]
    fn a_documents_password_is_hashed_once() {
        let now = Settings::defaults();
        let c = Change {
            lan_password: Some(Some("eight888".to_owned())),
            panel_pin: Some(Some("1234".to_owned())),
            ..Default::default()
        };
        let out = tried(now.clone(), vec![c]).unwrap();
        assert!(out[0].lan_password.is_none() && out[0].panel_pin.is_none());
        let lan = out[0].lan_password_hash.clone().flatten().unwrap();
        let pin = out[0].panel_pin_hash.clone().flatten().unwrap();
        assert!(idn_web::verify_password(&lan, "eight888"));
        assert!(idn_web::verify_password(&pin, "1234"));
        // Made from the hash, it is the one kept.
        let mut s = now.clone();
        apply_to(&mut s, &Prepared::new(out[0].clone(), &now).unwrap()).unwrap();
        assert_eq!(s.lan_password.as_deref(), Some(lan.as_str()));
        // Turned off: still off.
        let off = Change {
            lan_password: Some(None),
            ..Default::default()
        };
        let out = tried(now.clone(), vec![off]).unwrap();
        assert_eq!(out[0].lan_password_hash, Some(None));
        let short = Change {
            lan_password: Some(Some("door".to_owned())),
            ..Default::default()
        };
        assert!(tried(now, vec![short]).is_err());
    }
}
