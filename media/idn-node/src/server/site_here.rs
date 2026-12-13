//! A new site on this machine (idn-node.md §N.11.7): the IDN
//! Appliance's first start sets one up when none is found, or when its person chooses to
//! instead of joining one. The Site Manager's keys made in its folder here, this machine's
//! own certificate issued from them before it runs (no join, no code: the Node holds the
//! new site's keys itself), the Site Manager switched on with its site password, and this
//! machine's server set to it.

use super::*;
use idn_authority::{Authority, AuthorityConfig};

/// The server of a site this machine runs: its own Site Manager's discovery port.
pub(crate) const OWN_SERVER: &str = "127.0.0.1:5959";

impl NodeCore {
    /// Makes a new site here with `password` (its Site Manager's panel; the one minimum,
    /// [`idn_web::MIN_PASSWORD`]). Refused while this machine is in a site
    /// already.
    pub fn create_site(&self, password: &str) -> io::Result<()> {
        // One at a time (a double click, or the panel and the LAN panel at once: two CAs
        // made, the machine pinning one and its Site Manager using the other).
        static MAKING: Mutex<()> = Mutex::new(());
        let _one = MAKING.lock_ok();
        idn_web::check_password_rules(password)
            .map_err(|e| idn_common::err::invalid_input(format!("the site password: {e}")))?;
        let s = self.settings();
        // (A site reached by the link only is active with no server: in a site all the
        // same.)
        if s.server.is_some() || s.site.is_some() || s.sitemanager.on {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "this machine is in a site already (or runs one)",
            ));
        }
        // A site this machine ran before (its Site Manager off since): set aside, not
        // reused — its devices, users and denials would carry over into the "new" site,
        // and one that had denied this machine refused it for good (bug round 2026-11-09).
        let old = self.site_manager_dir();
        if old.join("ca.key").exists() {
            let secs = idn_common::epoch::secs();
            let mut name = old.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".old-{secs}"));
            std::fs::rename(&old, old.with_file_name(&name))?;
            self.log(&format!(
                "site: the site this machine ran before set aside ({})",
                name.to_string_lossy()
            ));
        }
        let dir = self.make_site_manager_dir()?;
        // The site's keys, and this machine's certificate from them, while nothing else
        // has the folder open (the Site Manager starts below).
        let (ca, cert) = {
            let authority = Authority::open(AuthorityConfig {
                state_dir: dir,
                passphrase: None,
            })?;
            // (Its join mode is the Site Manager's to set, in its settings store, as it
            // starts a new site: an option set here went to a file it doesn't read.)
            let (cert, _) = authority.enrol_approved(&self.device_key.spki(), &s.name, "app")?;
            (authority.ca_der(), cert)
        };
        // In a slot of its own (§N.43), found by its server below: a slot of a site this
        // machine ran before goes first (its Site Manager set aside above), or the server
        // found that one and the machine came up with the old CA (bug run 2026-12-02).
        for old in self.slots() {
            if self.record(&old).server == OWN_SERVER {
                self.drop_slot(&old);
            }
        }
        let slot = self.new_slot()?;
        idn_open_protocol::trust::install_issued(&self.slot_dir(&slot), &ca, &cert)?;
        self.save_record(
            &slot,
            &sites::SiteRecord {
                id: idn_open_protocol::trust::pki::Anchor::new(ca.clone())
                    .map(|a| a.ca_id().to_owned())
                    .unwrap_or_default(),
                name: idn_open_protocol::discovery::hostname(),
                server: OWN_SERVER.to_owned(),
                last_active: idn_common::epoch::secs(),
                ..Default::default()
            },
        );
        self.log(&format!(
            "site: a new site made on this machine (its Site Manager on port {}), this machine in it",
            s.sitemanager.port.unwrap_or(idn_common::ports::SITE_MANAGER)
        ));
        self.set(Change {
            sitemanager: vec![
                ("on".into(), "true".into()),
                ("password".into(), password.into()),
            ],
            server: Some(Some(OWN_SERVER.to_owned())),
            auto_site: Some(false),
            ..Default::default()
        })
    }
}

impl NodeCore {
    /// This machine's key (its SPKI, hex), for the Site Manager it runs.
    pub fn device_spki_hex(&self) -> String {
        idn_common::hex::hex(&self.device_key.spki())
    }

    /// After a restore of the Site Manager this machine runs (the site restores itself;
    /// F6-4): the certificate it issued to this machine from the
    /// restored keys, taken in, and the site joined again with it. Nothing when there is
    /// none.
    pub fn take_host_issued(&self, dir: &std::path::Path) {
        use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
        let (ca_p, cert_p) = (dir.join(HOST_CA), dir.join(HOST_CERT));
        if !cert_p.exists() {
            return;
        }
        let active = self.settings().site;
        let r = std::fs::read(&ca_p).and_then(|ca| {
            let cert = std::fs::read(&cert_p)?;
            // Into the slot of the site this machine runs (§N.43): the active one when it
            // is that site's, else one remembered there, else a new one. Never another
            // site's: its certificate written over broke that membership (bug run 2026-12).
            let own = |slot: &String| self.record(slot).server == OWN_SERVER;
            let slot = match active.clone().filter(own) {
                Some(slot) => slot,
                None => match self.slots().into_iter().find(own) {
                    Some(slot) => slot,
                    None => self.new_slot()?,
                },
            };
            idn_open_protocol::trust::install_issued(&self.slot_dir(&slot), &ca, &cert)?;
            // Its record names the restored site (a new slot's named none, so it was
            // never found and joined).
            let mut rec = self.record(&slot);
            rec.id = idn_open_protocol::trust::pki::Anchor::new(ca)
                .map(|a| a.ca_id().to_owned())
                .unwrap_or_default();
            rec.server = OWN_SERVER.to_owned();
            if rec.name.is_empty() {
                rec.name = idn_open_protocol::discovery::hostname();
            }
            self.save_record(&slot, &rec);
            Ok(slot)
        });
        let _ = std::fs::remove_file(&cert_p);
        let _ = std::fs::remove_file(&ca_p);
        let taken = "site: restored from a backup: this machine's certificate from the restored site's keys";
        match r {
            Ok(slot) if active.as_deref() == Some(slot.as_str()) => {
                self.log(taken);
                self.rebuild_member();
            }
            // In no site: the restored one made the active site, by its server, as a new
            // site here is ([`Self::create_site`]).
            Ok(_) if active.is_none() => match self.set(Change {
                server: Some(Some(OWN_SERVER.to_owned())),
                ..Default::default()
            }) {
                Ok(()) => self.log(&format!("{taken}; the site joined")),
                Err(e) => self.log(&format!("{taken}; joining it: {e}")),
            },
            // In another site: that one stays active; the restored one is remembered.
            Ok(slot) => self.log(&format!(
                "{taken}, remembered ({slot}): this machine stays in its active site"
            )),
            Err(e) => self.log(&format!(
                "site: restored from a backup, but this machine's certificate couldn't be taken in: {e}"
            )),
        }
    }
}
