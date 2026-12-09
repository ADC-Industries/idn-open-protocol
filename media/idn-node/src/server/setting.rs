//! Changing the Node's settings.

use super::requests::Req;
use super::*;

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
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the simple-mode PIN is set by the site's Site Manager",
            ));
        }
        let pin_hash = match (c.panel_pin.take(), c.panel_pin_hash.take()) {
            (Some(Some(p)), _) if !p.trim().is_empty() => {
                let p = p.trim();
                if !(4..=32).contains(&p.chars().count()) {
                    return Err(idn_common::err::invalid_input(
                        "the PIN: 4 to 32 characters",
                    ));
                }
                Some(Some(idn_open_protocol::web::hash_password(p)?))
            }
            (Some(_), _) => Some(None),
            (None, Some(h)) => Some(h.filter(|h| h.starts_with("$argon2"))),
            (None, None) => None,
        };
        // Argon2id takes a moment: before the lock. (The slow hashes made before the
        // settings are locked: every status waited behind them, deep bug run 2026-11-09.)
        let lan_hash = match (c.lan_password.take(), c.lan_password_hash.take()) {
            (Some(Some(p)), _) if !p.is_empty() => {
                // The one minimum for a new password (consistency round 2026-12-02); a
                // hash already set keeps working.
                idn_open_protocol::web::PasswordGate::check_password_rules(&p)
                    .map_err(idn_common::err::invalid_input)?;
                Some(Some(idn_open_protocol::web::hash_password(&p)?))
            }
            (Some(_), _) => Some(None),
            (None, Some(h)) => Some(h.filter(|h| h.starts_with("$argon2"))),
            (None, None) => None,
        };
        let psk_new = match c.passphrase.take() {
            Some(v) => Some(match v.filter(|v| !v.is_empty()) {
                Some(p) => Some(SiteKey::psk(&p)?),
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
    /// pushed values for them give way to it (§N.43.1).
    fn keys(&self) -> Vec<String> {
        let c = &self.c;
        let mut k: Vec<String> = Vec::new();
        let mut one = |on: bool, name: &str| {
            if on {
                k.push(name.to_owned());
            }
        };
        one(c.name.is_some(), "name");
        one(c.interface.is_some(), "interface");
        one(c.require.is_some(), "require");
        one(self.lan_hash.is_some(), "lan_password");
        one(self.pin_hash.is_some(), "panel_pin");
        one(c.panel_site_only.is_some(), "panel_site_only");
        one(c.services_off.is_some(), "services_off");
        one(c.approve_programs.is_some(), "approve_programs");
        one(c.clock.is_some(), "clock");
        one(c.clock_domain.is_some(), "clock_domain");
        one(c.clock_protocol.is_some(), "clock_protocol");
        one(c.clock_priority.is_some(), "clock_priority");
        one(c.audio_rate.is_some(), "audio_rate");
        for (prefix, edits) in [
            ("video.", &c.video),
            ("audio.", &c.audio),
            ("capture.", &c.capture),
            ("sitelink.", &c.sitelink),
            ("aes67.", &c.aes67),
            ("listen.", &c.listen),
            ("data.", &c.data),
            ("omt.", &c.omt),
            ("captions.", &c.captions),
            ("netaudio.", &c.netaudio),
            ("routers.", &c.routers),
            ("apps.", &c.apps),
        ] {
            k.extend(edits.iter().map(|(x, _)| format!("{prefix}{x}")));
        }
        if c.service.is_some() || c.service_auto.is_some() {
            k.push("service_on".into());
            k.push("service_off".into());
        }
        k
    }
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
    // announcing itself; bug round 2026-11-09).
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
                return Err(idn_common::err::invalid_input(format!("no service {id:?}")));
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
            return Err(idn_common::err::invalid_input(format!("no service {id:?}")));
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
        // itself so; bug run 2026-11-24).
        if path.chars().chain(app.chars()).any(char::is_control) {
            return Err(idn_common::err::invalid_input(
                "program: no control characters in its path or name",
            ));
        }
        s.programs.retain(|r| r.path != *path);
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

/// A Site Manager's settings message (§N.11.2) as a change of settings (`from_site`).
pub(crate) fn change_from_message(m: &Element) -> Change {
    Change {
        name: m.attr("name").map(str::to_owned),
        interface: m
            .attr("interface")
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
        require: m
            .attr("require")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        lan_password_hash: m
            .attr("lan_password")
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
        panel_pin_hash: m
            .attr("panel_pin")
            .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
        panel_site_only: m
            .attr("panel_site_only")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        from_site: true,
        site_lock: m
            .attr("site_lock")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        services_off: m.attr("services_off").map(str::to_owned),
        approve_programs: m
            .attr("approve_programs")
            .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
        video: video_edits(m),
        audio: audio_edits(m),
        capture: capture_edits(m),
        sitelink: sitelink_edits(m),
        aes67: aes67_edits(m),
        listen: listen_edits(m),
        data: data_edits(m),
        omt: omt_edits(m),
        captions: captions_edits(m),
        netaudio: netaudio_edits(m),
        routers: routers_edits(m),
        // Not from the site: running a Site Manager is this machine's own choice.
        sitemanager: Vec::new(),
        apps: apps_edits(m),
        service: service_switch(m),
        clock: m.attr("clock").map(|v| !idn_common::switches::says_off(v)),
        clock_domain: m.attr("clock_domain").and_then(|v| v.parse().ok()),
        clock_protocol: m
            .attr("clock_protocol")
            .and_then(idn_open_protocol::ptp::Protocol::parse),
        clock_priority: m.attr("clock_priority").map(|v| v.parse().ok()),
        audio_rate: m
            .attr("audio_rate")
            .map(idn_open_protocol::node::rate::parse),
        ..Default::default()
    }
}

impl NodeCore {
    /// Changes settings (§N.4.2). Restarts the membership when the name, server, active
    /// site or passphrase changed, or an admin code was given. A server set switches to
    /// the remembered site there, or starts joining a new one with the active site kept
    /// remembered (§N.43.2).
    pub fn set(&self, c: Change) -> io::Result<()> {
        let _one_at_a_time = self.changing.lock_ok();
        self.set_held(c)
    }

    /// [`Self::set`] with `changing` held by the caller (a site's message, checked to be
    /// from the active membership under the same hold).
    fn set_held(&self, mut c: Change) -> io::Result<()> {
        // Locked by the site (N4, idn-site-manager.md §SM.3): changes come from the Site Manager only, and the
        // lock itself too.
        if !c.from_site && (c.site_lock.is_some() || self.site_locked()) {
            return Err(locked());
        }
        let before = self.settings();
        // The Site Manager's password, written to its folder once the rest is good.
        let sitemanager_password = c
            .sitemanager
            .iter()
            .find(|(k, _)| k == "password")
            .map(|(_, v)| v.clone());
        let sitemanager_hash = match &sitemanager_password {
            // (As the Site Manager's own `set_password`: 8.)
            Some(p) if p.chars().count() < 8 => {
                return Err(idn_common::err::invalid_input(
                    "the Site Manager's password: use at least 8 characters",
                ));
            }
            Some(p) => Some(idn_open_protocol::web::hash_password(p)?),
            None => None,
        };
        let admin_code = c.admin_code.take();
        let from_site = c.from_site;
        if c.service.is_some() || c.service_auto.is_some() || c.service_now.is_some() {
            self.service_changes.fetch_add(1, Ordering::Relaxed);
        }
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
        // as an unjoined site for good; bug run 2026-12-02). Only that one: a slot made at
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
        // ran; bug run 2026-12-02.)
        let leaving_own = base.server != before.server
            && before.server.as_deref() == Some(super::site_here::OWN_SERVER)
            && before.sitemanager.on
            && !sitemanager_given;
        if leaving_own {
            base.sitemanager.on = false;
        }
        let s = base;
        // Its folder, and the password in it, before the save: failing after it left a
        // site running with none, and the panel's retry skipped making it (bug round
        // 2026-11-09).
        if s.sitemanager.on || sitemanager_hash.is_some() {
            let dir = self.make_site_manager_dir().map_err(undo_slots)?;
            if let Some(h) = &sitemanager_hash {
                idn_open_protocol::trust::pki::write_private(
                    &dir.join(idn_open_protocol::web::SITE_PASSWORD_FILE),
                    h.as_bytes(),
                )
                .map_err(undo_slots)?;
            }
        }
        // The machine's own settings (§N.43.1): a change made here is its own too, and the
        // active site's pushed values for it give way. (One from the site is the site's.)
        if !from_site {
            let mut own = self.own_settings();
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
                    if let Err(e) = self.save_own(&own) {
                        self.log(&format!("settings: keeping the machine's own: {e}"));
                    }
                }
                Err(e) => self.log(&format!("settings: the machine's own: {e}")),
            }
            if before.site.is_some() && before.site == s.site {
                self.drop_pushed(&p_own.keys());
            }
        }
        {
            let mut held = self.settings.lock_ok();
            s.save(&self.dir.join(SETTINGS_FILE)).map_err(undo_slots)?;
            *held = s.clone();
        }
        if leaving_own && let Some(slot) = &before.site {
            // That site's membership goes with its Site Manager switched off.
            self.drop_slot(slot);
        } else if s.site != before.site {
            // The slot left, if a join there never finished.
            self.let_go_unjoined(before.site.as_deref());
        }
        let site_changed = s.site != before.site;
        if site_changed {
            *self.routes.lock_ok() = RouteTable::load(&self.site_file("routes.xml"));
        }
        let clock_changed = s.clock != before.clock
            || s.interface != before.interface
            || hosts_server(&s) != hosts_server(&before);
        let restart = s.name != before.name
            || s.server != before.server
            || site_changed
            || s.psk != before.psk
            || admin_code.is_some();
        self.apply_library();
        self.log("settings changed");
        // "Not now" (no search) or an address typed in: a site being asked isn't any more.
        if (!s.auto_site || s.server.is_some()) && self.trial_site().is_some() {
            if let Some(t) = self.trial_site.lock_ok().take()
                && let Some(slot) = t.slot
                && s.site.as_deref() != Some(slot.as_str())
            {
                self.drop_slot(&slot);
            }
            if !restart {
                self.rebuild_member(None);
            }
        }
        if restart {
            self.rebuild_member(admin_code);
        }
        if clock_changed {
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
    ) -> Result<Vec<Element>, String> {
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
    fn restart_service(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        // Only one that runs (a restart switched on a service that was off; bug run P).
        match self.settings().services().into_iter().find(|x| x.id == id) {
            None => return Err(format!("no service {id:?}")),
            Some(x) if !x.on => return Err(format!("{id} isn't on: nothing to restart")),
            Some(_) => {}
        }
        // (From the site: a machine the site locked takes it too; bug run 2026-11-24.)
        self.set(super::Change {
            service_now: Some((id.clone(), false)),
            from_site: true,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
        // (On again unless something else switched services meanwhile: someone
        // switched it off, or the Node stopped.)
        let at = self.service_changes.load(Ordering::Relaxed);
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if me.service_changes.load(Ordering::Relaxed) != at {
                return;
            }
            let _ = me.set(super::Change {
                service_now: Some((id, true)),
                from_site: true,
                ..Default::default()
            });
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
        if let Some(v) = m.attr("clock_protocol")
            && idn_open_protocol::ptp::Protocol::parse(v).is_none()
        {
            return reply
                .with_attr("ok", "false")
                .with_attr("error", "clock_protocol: v2, v1 or both");
        }
        if let Some(v) = m.attr("audio_rate")
            && !v.is_empty()
            && idn_open_protocol::node::rate::parse(v).is_none()
        {
            return reply.with_attr("ok", "false").with_attr(
                "error",
                "audio_rate: 44100, 48000 or 96000 (empty: the site's)",
            );
        }
        // A command from the site (a client's Site page: identify, restart a service, the
        // logs; `idn_open_protocol::node::command`): the one handler, as over the link.
        if let Some(c) = idn_open_protocol::node::command::Command::from_node_set(m) {
            return match self.do_command(&c) {
                Ok(logs) => logs
                    .into_iter()
                    .fold(reply.with_attr("ok", "true"), Element::with_child),
                Err(e) => reply.with_attr("ok", "false").with_attr("error", &e),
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
            // (Only the active site's: one switched away from has no say here.)
            if self.enrollment().is_none_or(|e| !Arc::ptr_eq(&e, from)) {
                return reply
                    .with_attr("ok", "false")
                    .with_attr("error", "this machine's active site changed: not applied");
            }
            return match serde_json::from_str::<serde_json::Value>(v) {
                Ok(cfg) if cfg.is_object() => {
                    if self.take_site_settings(cfg) {
                        reply.with_attr("ok", "true")
                    } else {
                        reply
                            .with_attr("ok", "false")
                            .with_attr("error", "the Node's modules aren't running here")
                    }
                }
                _ => reply
                    .with_attr("ok", "false")
                    .with_attr("error", "site_settings: a JSON object"),
            };
        }
        // An update, or back to the programs before it (idn-site-manager.md §SM.9).
        if let Some(u) = m.children_named("update").next() {
            return match self.take_update(u) {
                Ok(()) => reply.with_attr("ok", "true"),
                Err(e) => reply
                    .with_attr("ok", "false")
                    .with_attr("error", &e.to_string()),
            };
        }
        if m.children_named("rollback").next().is_some() {
            // Not while one downloads or installs, on either path: it went on and installed
            // after the rollback (bug run 2026-11-24). Rolled back once it is in.
            let _busy = match idn_open_protocol::update::take_busy(&self.dir) {
                Ok(b) => b,
                Err(_) => {
                    return reply.with_attr("ok", "false").with_attr(
                        "error",
                        "an update is downloading or installing: roll back once it is done",
                    );
                }
            };
            *self.update.lock_ok() = None;
            return match crate::update::rollback(&self.dir, self.service.load(Ordering::Relaxed)) {
                Ok(()) => reply.with_attr("ok", "true"),
                Err(e) => reply
                    .with_attr("ok", "false")
                    .with_attr("error", &e.to_string()),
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
                    Err(e) => reply.with_attr("ok", "false").with_attr("error", &e),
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
                    Err(e) => reply.with_attr("ok", "false").with_attr("error", &e),
                };
            }
            return match self.netaudio_do(d) {
                Ok(said) => reply.with_attr("ok", "true").with_attr("did", &said),
                Err(e) => reply.with_attr("ok", "false").with_attr("error", &e),
            };
        }
        // The Site Manager's matrix asks for this machine's levels (idn-routing.md §A.15).
        if m.children_named("levels").next().is_some() {
            return reply
                .with_attr("ok", "true")
                .with_child(self.levels_element());
        }
        // Route changes ride in the same message (idn-routing.md §A.4), all or none: the
        // whole message read and checked first, the settings (what a Node may refuse) put
        // in before the routes, floors and latencies (applied first, routes stayed in force
        // while the answer said the message failed; bug round F, F6-10).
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
            // new one, and its values kept as the new site's pushed ones (bug run
            // 2026-12-02).
            let _one_at_a_time = self.changing.lock_ok();
            if self.enrollment().is_none_or(|e| !Arc::ptr_eq(&e, from)) {
                return Err(io::Error::other(
                    "this machine's active site changed: not applied",
                ));
            }
            if settings {
                self.set_held(change_from_message(m))?;
                self.keep_pushed(m);
            }
            if !routes.is_empty() {
                self.apply_routes(&routes, true)?;
            }
            // Receivers' sync-group floors (§A.14): `ms` empty clears one.
            for f in m.children_named("receiver_floor") {
                self.set_receiver_floor(
                    f.attr("receiver").unwrap_or(""),
                    f.attr("ms").and_then(|v| v.parse().ok()),
                );
            }
            // Receivers' latencies (idn-routing.md §A.12): `ms` empty clears one.
            for (receiver, ms) in latencies {
                self.set_receiver_latency(&receiver, ms, true)?;
            }
            Ok(())
        });
        match r {
            Ok(()) => {
                self.log("settings changed by the Site Manager");
                reply = reply.with_attr("ok", "true");
            }
            Err(e) => {
                reply = reply
                    .with_attr("ok", "false")
                    .with_attr("error", &e.to_string());
            }
        }
        reply
    }

    pub(super) fn req_set(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        // Who may use the Node (§N.8.1) is changed from the panel, or by root or an
        // elevated administrator: any program may run `idn-node set`, allowed as
        // the Node's own tool, so a pending one approved itself with it (deep bug
        // run 2026-11-09).
        // (While programs need approval, also the LAN password, the site and its
        // passphrase: with the LAN password set, a pending program logged in to the
        // LAN panel and turned approval off; F6-1.)
        // (And the site's Site Manager: its password is the site administrator's;
        // bug review 3.)
        let approvals = m.attr("approve_programs").is_some()
            || ["allow", "block", "forget"]
                .iter()
                .any(|a| m.attr(&format!("program_{a}")).is_some())
            || m.attrs.iter().any(|(k, _)| k.starts_with("sitemanager."))
            || (self.settings().approve_programs
                && ["lan_password", "passphrase", "server"]
                    .iter()
                    .any(|k| m.attr(k).is_some()));
        if approvals && !self.clients.lock_ok().get(&cid).is_some_and(|c| c.admin) {
            return rq.error(
                "denied",
                "which programs may use the Node is set in the panel, or as root / an elevated administrator",
            );
        }
        if let Some(v) = m.attr("clock_protocol")
            && idn_open_protocol::ptp::Protocol::parse(v).is_none()
        {
            return rq.error("bad_value", "clock_protocol: v2, v1 or both");
        }
        if let Some(v) = m.attr("audio_rate")
            && !v.is_empty()
            && idn_open_protocol::node::rate::parse(v).is_none()
        {
            return rq.error(
                "bad_value",
                "audio_rate: 44100, 48000 or 96000 (empty: the site's)",
            );
        }
        let opt = |k: &str| {
            m.attr(k)
                .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty()))
        };
        let r = self.set(Change {
            name: m.attr("name").map(str::to_owned),
            server: opt("server"),
            interface: opt("interface"),
            passphrase: opt("passphrase"),
            require: m
                .attr("require")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            admin_code: m
                .attr("admin_code")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            lan_password: opt("lan_password"),
            lan_password_hash: None,
            panel_pin: m.attr("panel_pin").map(|v| Some(v.to_owned())),
            panel_pin_hash: None,
            panel_site_only: None,
            from_site: false,
            site_lock: None,
            services_off: None,
            auto_site: m
                .attr("auto_site")
                .map(|v| !idn_common::switches::says_off(v)),
            video: video_edits(m),
            audio: audio_edits(m),
            capture: capture_edits(m),
            sitelink: sitelink_edits(m),
            aes67: aes67_edits(m),
            listen: listen_edits(m),
            data: data_edits(m),
            omt: omt_edits(m),
            captions: captions_edits(m),
            netaudio: netaudio_edits(m),
            routers: routers_edits(m),
            sitemanager: sitemanager_edits(m),
            apps: apps_edits(m),
            sites: sites_edits(m),
            service: service_switch(m),
            service_now: service_now_switch(m),
            service_auto: None,
            keep_awake: None,
            clock: m.attr("clock").map(|v| !idn_common::switches::says_off(v)),
            clock_domain: m.attr("clock_domain").and_then(|v| v.parse().ok()),
            clock_protocol: m
                .attr("clock_protocol")
                .and_then(idn_open_protocol::ptp::Protocol::parse),
            clock_priority: m.attr("clock_priority").map(|v| v.parse().ok()),
            audio_rate: m
                .attr("audio_rate")
                .map(idn_open_protocol::node::rate::parse),
            approve_programs: m
                .attr("approve_programs")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            link_requests: m
                .attr("link_requests")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            program: ["allow", "block", "forget"].iter().find_map(|a| {
                let path = m.attr(&format!("program_{a}"))?;
                Some((a.to_string(), path.to_owned(), self.app_of(path)))
            }),
        });
        match r {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("bad", &e.to_string()),
        }
    }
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
    if want.name != now.name {
        c.name = Some(want.name.clone());
    }
    if want.server != now.server {
        c.server = Some(want.server.clone());
    }
    if want.interface != now.interface {
        c.interface = Some(want.interface.clone());
    }
    let flag = |a: bool, b: bool| (a != b).then_some(b);
    c.require = flag(now.require, want.require);
    c.auto_site = flag(now.auto_site, want.auto_site);
    c.keep_awake = flag(now.keep_awake, want.keep_awake);
    c.approve_programs = flag(now.approve_programs, want.approve_programs);
    c.link_requests = flag(now.link_requests, want.link_requests);
    if want.audio_rate != now.audio_rate {
        c.audio_rate = Some(want.audio_rate);
    }
    if want.services_off != now.services_off {
        c.services_off = Some(want.services_off.text());
    }
    c.clock = flag(now.clock.on, want.clock.on);
    if want.clock.domain != now.clock.domain {
        c.clock_domain = Some(want.clock.domain);
    }
    if want.clock.protocol != now.clock.protocol {
        c.clock_protocol = Some(want.clock.protocol);
    }
    if want.clock.priority1 != now.clock.priority1 {
        c.clock_priority = Some(want.clock.priority1);
    }
    let on_off = |b: bool| if b { "on" } else { "off" }.to_owned();
    if want.sites.auto_switch != now.sites.auto_switch {
        c.sites
            .push(("auto_switch".into(), on_off(want.sites.auto_switch)));
    }
    if want.sites.switch_after != now.sites.switch_after {
        c.sites
            .push(("switch_after".into(), want.sites.switch_after.to_string()));
    }
    if want.sites.max != now.sites.max {
        c.sites.push(("max".into(), want.sites.max.to_string()));
    }
    {
        use idn_open_protocol::node::bridges as br;
        c.video = table_edits(
            &now.video,
            &want.video,
            &idn_open_protocol::node::video::KEYS,
        );
        c.audio = table_edits(&now.audio, &want.audio, &br::AUDIO_KEYS);
        c.capture = table_edits(&now.capture, &want.capture, &["screens", "webcams"]);
        c.sitelink = table_edits(&now.sitelink, &want.sitelink, &br::SITELINK_KEYS);
        c.aes67 = table_edits(&now.aes67, &want.aes67, &br::AES67_KEYS);
        c.listen = table_edits(&now.listen, &want.listen, &br::LISTEN_KEYS);
        c.data = table_edits(&now.data, &want.data, &br::DATA_KEYS);
        c.omt = table_edits(&now.omt, &want.omt, &br::OMT_KEYS);
        c.captions = table_edits(&now.captions, &want.captions, &br::CAPTIONS_KEYS);
        c.netaudio = table_edits(&now.netaudio, &want.netaudio, &br::NETAUDIO_KEYS);
        c.routers = table_edits(&now.routers, &want.routers, &br::ROUTERS_KEYS);
        c.sitemanager = table_edits(&now.sitemanager, &want.sitemanager, &br::SITE_MANAGER_KEYS);
        c.apps = table_edits(&now.apps, &want.apps, &br::APPS_KEYS);
    }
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
        let mut trial = now;
        for c in &changes {
            let p = Prepared::new(c.clone(), &trial)?;
            apply_to(&mut trial, &p)?;
        }
        for c in changes {
            self.set(c)?;
        }
        Ok(())
    }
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
        let old = idn_open_protocol::web::hash_password("door").unwrap();
        let c = Change {
            lan_password_hash: Some(Some(old)),
            ..Default::default()
        };
        assert!(Prepared::new(c, &now).is_ok());
    }
}
