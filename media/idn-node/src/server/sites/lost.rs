//! A start that found the settings document (`node.toml`) damaged or gone (§N.43.4, §N.45):
//! the machine goes on with its own settings (`own.toml`) and the one site it remembers;
//! with several, which was active isn't known until a person says so, and what waits in the
//! outbox stays for it meanwhile.

use super::*;
use idn_common::fsutil::still_there;

impl NodeCore {
    /// What became of the settings document, when it was damaged or gone at the start:
    /// until a site is chosen or left, or the next start that finds nothing wrong.
    pub(in crate::server) fn settings_lost(&self) -> Option<String> {
        self.settings_lost.lock_ok().clone()
    }

    /// Whether which remembered site is the active one was lost with the settings document.
    /// (No telling counts as lost: the outbox isn't emptied by a guess.)
    pub(in crate::server) fn site_unknown(&self) -> bool {
        still_there(&self.dir.join(SITE_UNKNOWN))
    }

    /// The active site, or that there is none, is known: chosen, or left.
    pub(in crate::server) fn site_known(&self) {
        *self.settings_lost.lock_ok() = None;
        self.forget_site_unknown();
    }

    fn forget_site_unknown(&self) {
        if let Err(e) = std::fs::remove_file(self.dir.join(SITE_UNKNOWN))
            && e.kind() != io::ErrorKind::NotFound
        {
            self.log(&format!("sites: {SITE_UNKNOWN}: {e}"));
        }
    }

    /// After the settings document was read (`changing` held, or at the start): `damaged`,
    /// what was wrong with one just set aside. The machine's own settings are then in force
    /// again, with its site when it remembers just one, and saved. (It ran on the defaults,
    /// out of its site, and the next save took "no site" for a choice: the outbox was
    /// emptied.) With several sites, or a document that is gone, only noted: the site is a
    /// person's to choose.
    pub(in crate::server) fn settle_lost_settings(&self, damaged: Option<String>) {
        let now = self.settings();
        if now.site.is_some() || now.server.is_some() {
            return self.site_known();
        }
        let mut joined = self.slots();
        joined.retain(|slot| self.slot_joined(slot));
        let (just_damaged, why) = match (damaged, joined.is_empty()) {
            (Some(why), _) => (true, why),
            (None, true) => return self.site_known(),
            (None, false) => match std::fs::read_to_string(self.dir.join(SITE_UNKNOWN)) {
                Ok(why) => (false, why),
                Err(e) if e.kind() != io::ErrorKind::NotFound => (false, e.to_string()),
                Err(_) if still_there(&self.dir.join(SETTINGS_FILE)) => return,
                Err(_) => (false, format!("{SETTINGS_FILE} is gone")),
            },
        };
        *self.settings_lost.lock_ok() = Some(why.clone());
        // (Noted before anything is saved: a document saved without a site says "none".)
        if !joined.is_empty()
            && !self.site_unknown()
            && let Err(e) =
                idn_common::fsutil::write_atomic(&self.dir.join(SITE_UNKNOWN), why.as_bytes())
        {
            self.log(&format!("sites: {SITE_UNKNOWN}: {e}"));
        }
        if !just_damaged {
            return;
        }
        let one = match joined.as_slice() {
            [slot] => {
                let r = self.record(slot);
                (!r.revoked && !r.unread).then_some(slot.as_str())
            }
            _ => None,
        };
        let own = self.own_settings().and_then(|own| {
            let mut s = self.compose(&own, one)?;
            // (The ports already open stay for this run; the network's panel follows its
            // setting, unless one was given for this run.)
            if now.saved_ports.is_some() {
                s.saved_ports = Some((s.panel_port, s.lan_port));
                s.panel_port = now.panel_port;
                if now.lan_port != LAN_PANEL_PORT {
                    s.lan_port = now.lan_port;
                }
            }
            s.services_now = now.services_now.clone();
            s.save(&self.dir.join(SETTINGS_FILE))?;
            Ok(s)
        });
        match own {
            Ok(s) => {
                *self.settings.lock_ok() = s;
                if let Some(slot) = one {
                    self.forget_site_unknown();
                    *self.routes.lock_ok() = RouteTable::load(&self.site_file("routes.xml"));
                    self.log(&format!(
                        "sites: the settings were damaged: the machine's own are in force again, \
                         in the one site it remembers ({slot})"
                    ));
                }
            }
            Err(e) => self.log(&format!(
                "settings: the machine's own aren't in force again: {e}"
            )),
        }
    }
}
