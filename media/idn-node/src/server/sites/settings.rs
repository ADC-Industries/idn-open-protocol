//! The machine's own settings (`own.toml`) and a site's pushed values laid over them while
//! that site is active (§N.43.1).

use super::*;

impl SiteRecord {
    /// Its pushed values but the services it switched, as a Site Manager's settings
    /// message.
    fn as_message(&self) -> Element {
        let mut m = Element::new("idn_node_set");
        for (k, v) in &self.pushed {
            if !k.starts_with(PUSHED_SERVICE) {
                m = m.with_attr(k, v);
            }
        }
        m
    }

    /// The services it switched on or off: (id, on), each service once.
    fn pushed_services(&self) -> impl Iterator<Item = (String, bool)> + '_ {
        self.pushed.iter().filter_map(|(k, v)| {
            let id = k.strip_prefix(PUSHED_SERVICE)?;
            Some((id.to_owned(), v == "on"))
        })
    }
}

/// The key a change of service `id` is kept under in a site's pushed values.
pub(in crate::server) fn pushed_service_key(id: &str) -> String {
    format!("{PUSHED_SERVICE}{id}")
}

impl NodeCore {
    /// The machine's own settings (without any site's pushed values).
    pub(in crate::server) fn own_settings(&self) -> Settings {
        let p = self.dir.join(OWN);
        if p.exists() {
            let mut s = Settings::load(&p);
            s.server = None;
            s.site = None;
            return s;
        }
        // (`own.toml` is made at the start: gone only if removed while the Node runs.)
        let mut s = self.settings();
        if let Some(slot) = s.site.clone() {
            s.psk = None;
            without_given_name(&mut s, &self.record(&slot));
        }
        s.server = None;
        s.site = None;
        s
    }

    pub(in crate::server) fn save_own(&self, s: &Settings) -> io::Result<()> {
        let mut s = s.clone();
        s.server = None;
        s.site = None;
        s.saved_ports = None;
        s.save(&self.dir.join(OWN))
    }

    /// The settings for `slot` active (or none): the machine's own with that site's
    /// pushed values over them; the ports and services switched for now as they are.
    pub(in crate::server) fn compose(&self, now: &Settings, slot: Option<&str>) -> Settings {
        let mut s = self.own_settings();
        s.panel_port = now.panel_port;
        s.lan_port = now.lan_port;
        s.saved_ports = now.saved_ports;
        s.services_now = now.services_now.clone();
        if let Some(slot) = slot {
            let r = self.record(slot);
            s.server = Some(r.server.clone()).filter(|v| !v.is_empty());
            s.site = Some(slot.to_owned());
            s.psk = r.psk;
            // The site's settings, then each service it switched (a message carries one
            // switch: each is a change of its own).
            let changes =
                std::iter::once(crate::server::setting::change_from_message(&r.as_message()))
                    .chain(r.pushed_services().map(|(id, on)| Change {
                        service: Some((id, on)),
                        from_site: true,
                        ..Default::default()
                    }));
            for c in changes {
                if let Err(e) = Prepared::new(c, &s).and_then(|p| apply_to(&mut s, &p).map(|_| ()))
                {
                    self.log(&format!("sites: {slot}'s settings: {e}"));
                }
            }
        }
        s
    }

    /// Keeps the settings a Site Manager pushed for its site (§N.43.1): laid over the
    /// machine's own again whenever that site is active.
    pub(in crate::server) fn keep_pushed(&self, m: &Element) {
        let Some(slot) = self.settings().site else {
            return;
        };
        let mut r = self.record(&slot);
        let before = r.pushed.clone();
        for (k, v) in &m.attrs {
            if NOT_KEPT.contains(&k.as_str()) {
                continue;
            }
            // A service switched on or off: kept per service, the latest word on it.
            match k.as_str() {
                "service_on" | "service_off" => {
                    let on = if k == "service_on" { "on" } else { "off" };
                    r.pushed.insert(pushed_service_key(v), on.to_owned());
                }
                _ => {
                    r.pushed.insert(k.clone(), v.clone());
                }
            }
        }
        if r.pushed != before {
            self.save_record(&slot, &r);
        }
    }

    /// A change made on this machine: the active site's pushed values for those keys go
    /// (the latest change wins, §N.43.1).
    ///
    /// (The slot and its record as they were when any went: for the caller to put back if
    /// its change fails.)
    pub(in crate::server) fn drop_pushed(&self, keys: &[String]) -> Option<(String, SiteRecord)> {
        let slot = self.settings().site?;
        let mut r = self.record(&slot);
        let was = r.clone();
        r.pushed.retain(|k, _| !keys.iter().any(|x| x == k));
        if r.pushed.len() == was.pushed.len() {
            return None;
        }
        self.save_record(&slot, &r);
        Some((slot, was))
    }

    /// At the start, a server set with no active slot (`node.toml` written by hand): the
    /// site there is made the active one as setting that server makes it (§N.43.4): the
    /// remembered site at that address, else a new slot to join it in.
    pub(in crate::server) fn take_server_without_slot(&self) {
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        let (Some(server), None) = (now.server.clone(), now.site.as_ref()) else {
            return;
        };
        let mut bare = now.clone();
        bare.server = None;
        let r = self
            .settings_for_server(&bare, Some(server.clone()))
            .and_then(|(mut s, made)| {
                // What the file said of that site stays with it: its lock and its panel
                // rule (they are the site's, so not in own.toml, and the slot is new).
                s.site_lock = now.site_lock;
                s.panel_site_only = now.panel_site_only;
                s.psk = s.psk.or(now.psk);
                let mut held = self.settings.lock_ok();
                match s.save(&self.dir.join(SETTINGS_FILE)) {
                    Ok(()) => {
                        *held = s;
                        Ok(())
                    }
                    Err(e) => {
                        drop(held);
                        if let Some(slot) = made {
                            self.drop_slot(&slot);
                        }
                        Err(e)
                    }
                }
            });
        match r {
            Ok(()) => {
                *self.routes.lock_ok() = RouteTable::load(&self.site_file("routes.xml"));
            }
            Err(e) => self.log(&format!("sites: the server {server} set by hand: {e}")),
        }
    }
}

/// Takes the name site `r` gave the machine out of `s`, where it is the one there: it is
/// that site's, not the machine's own.
fn without_given_name(s: &mut Settings, r: &SiteRecord) {
    if r.given_name().is_some_and(|n| n == s.name) {
        s.name = Settings::defaults().name;
        s.name_set = false;
    }
}

/// At the start, before the Node runs: the machine's own settings (`own.toml`) made from
/// `node.toml` when there are none yet (§N.43.4), without any site's.
pub(in crate::server) fn make_own_settings(dir: &Path, s: &Settings) -> io::Result<()> {
    if dir.join(OWN).exists() {
        return Ok(());
    }
    let mut own = s.clone();
    // A passphrase with a site (or a server) set is that site's: it goes with it.
    if own.site.is_some() || own.server.is_some() {
        own.psk = None;
    }
    if let Some(slot) = &s.site {
        without_given_name(&mut own, &SiteRecord::load(&dir.join(SITES_DIR).join(slot)));
    }
    own.server = None;
    own.site = None;
    own.saved_ports = None;
    // A site's lock is that site's, not the machine's own: kept in own.toml it locked
    // every later site (§N.43.3).
    own.site_lock = false;
    own.panel_site_only = false;
    own.save(&dir.join(OWN))
}
