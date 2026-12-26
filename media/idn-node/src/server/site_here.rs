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
        self.settings_known()?;
        let s = self.settings();
        // (A site reached by the link only is active with no server: in a site all the
        // same.)
        if s.server.is_some() || s.site.is_some() || s.sitemanager.on {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                Code::InSite.why("this machine is in a site already (or runs one)"),
            ));
        }
        // (The folder below may be the hosted one's: it was set aside under it.)
        if self.has_hosted_site_manager() {
            return Err(hosted_already());
        }
        // A site this machine ran before (its Site Manager off since): set aside, not
        // reused — its devices, users and denials would carry over into the "new" site,
        // and one that had denied this machine refused it for good.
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
        // found that one and the machine came up with the old CA.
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

/// Why this Node starts no Site Manager of its own beside the hosting program's
/// ([`NodeCore::set_own_site_manager`]): one site, one set of ports a machine.
pub(super) fn hosted_already() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        Code::Conflict.why("the program hosting this Node runs this machine's Site Manager"),
    )
}

impl NodeCore {
    /// Whether the program hosting this Node runs a Site Manager beside it
    /// ([`Self::set_own_site_manager`]).
    pub(crate) fn has_hosted_site_manager(&self) -> bool {
        self.own_site_manager.lock_ok().is_some()
    }

    /// The Site Manager the program hosting this Node runs beside it (`dir`, its folder;
    /// `server`, the address its machines reach its Discovery Server on, `HOST[:PORT]`),
    /// started with this machine as its host (its `Config::host`: [`Self::device_spki_hex`]
    /// and a name); `None`: none. This machine is then that site's own: the certificate
    /// that Site Manager issues it (at a start where this machine isn't in the site, or
    /// from a restored backup's keys) is taken in and its site made the active one, with
    /// no code or approval ([`Self::take_own_issued`], at once and at every pass of the
    /// Node's loop). Not kept: the host says it at each start.
    pub fn set_own_site_manager(&self, sm: Option<(PathBuf, String)>) {
        let sm = sm.map(|(d, s)| (d, s.trim().to_owned()));
        let dir = sm.as_ref().map(|(d, _)| d.clone());
        let before = std::mem::replace(&mut *self.own_site_manager.lock_ok(), sm);
        if let Some((old, _)) = before.filter(|(d, _)| dir.as_ref() != Some(d)) {
            self.cloud.hand_over(&old, false);
        }
        self.take_own_issued();
        self.follow_own_address();
        self.hand_over_folders();
    }

    /// The folders this machine's programs told the Node, handed to the Site Manager it runs
    /// (the hosting program's beside it, else the Node's own) while its site is the active
    /// one: that Site Manager copies them, as it sends its own machine no plan
    /// ([`crate::cloud::CloudCopy::hand_over`]). At each change, and at every pass of the
    /// Node's loop (its folder made, or put back from a backup, since).
    pub(crate) fn hand_over_folders(&self) {
        // (Not known now whether it runs the active site: as handed over last.)
        if self.settings_known().is_err() {
            return;
        }
        let beside = self.own_site_manager.lock_ok().clone();
        let dir = beside.map_or_else(|| self.site_manager_dir(), |(d, _)| d);
        let own = self.runs_own_site_now(&self.settings());
        self.cloud.hand_over(&dir, own);
    }

    /// The id of the site whose Site Manager the hosting program runs beside this Node
    /// ([`Self::set_own_site_manager`]): from the CA that Site Manager leaves in its folder.
    /// `None`: none said, or none there yet.
    fn own_site_id(&self) -> Option<String> {
        let (dir, _) = self.own_site_manager.lock_ok().clone()?;
        let ca = std::fs::read(dir.join(idn_open_protocol::backup::HOST_CA)).ok()?;
        idn_open_protocol::trust::pki::Anchor::new(ca)
            .ok()
            .map(|a| a.ca_id().to_owned())
    }

    /// Whether this machine runs the site active in `s` (its Site Manager): the one the
    /// Node runs itself (its server its own, §N.11.7), or the one the hosting program runs
    /// beside it when that site is the active one. Leaving, switching away, the
    /// auto-switch and a token join are refused then. Beside a hosted Site Manager the
    /// Node runs none itself, whatever its settings say. (Its `[sitemanager] on`, ignored,
    /// still held the machine in the site it ran before: the hosted one's was never made
    /// active.)
    pub(crate) fn runs_own_site_now(&self, s: &Settings) -> bool {
        if sites::runs_own_site(s) && !self.has_hosted_site_manager() {
            return true;
        }
        let Some(slot) = s.site.as_deref() else {
            return false;
        };
        self.own_site_id()
            .is_some_and(|id| self.record(slot).id == id)
    }

    /// The address given by [`Self::set_own_site_manager`] taken for its site when this
    /// machine is in it already (no new certificate): found by the site's CA the Site
    /// Manager leaves beside it. A Site Manager on another port at this start is then
    /// reached there. Nothing when the address is the same, or none is given.
    fn follow_own_address(&self) {
        // (At a later look, once the settings read.)
        if self.settings_known().is_err() {
            return;
        }
        let Some(server) = self
            .own_site_manager
            .lock_ok()
            .as_ref()
            .map(|(_, s)| s.clone())
        else {
            return;
        };
        if server.is_empty() {
            return;
        }
        let Some(id) = self.own_site_id() else {
            return;
        };
        let Some(slot) = self.slots().into_iter().find(|s| self.record(s).id == id) else {
            return;
        };
        if self.record(&slot).server == server {
            return;
        }
        match self.own_address(&slot, &server) {
            Ok(_) => self.log(&format!(
                "site: the Site Manager it runs beside is at {server} at this start"
            )),
            Err(e) => self.log(&format!(
                "site: the Site Manager it runs beside is at {server}, but that couldn't be kept: {e}"
            )),
        }
    }

    /// Site `slot`'s address set to `server` (none: as it is), its record saved; the active
    /// site's settings made from it again, so its membership runs there (its record alone
    /// was written back with the address the settings held). Whether the membership was
    /// started again for it.
    fn own_address(&self, slot: &str, server: &str) -> io::Result<bool> {
        let _one_at_a_time = self.changing.lock_ok();
        let mut rec = self.record(slot);
        if !server.is_empty() && rec.server != server {
            rec.server = server.to_owned();
            self.keep_record(slot, &rec)?;
        }
        let now = self.settings();
        if now.site.as_deref() != Some(slot) {
            return Ok(false);
        }
        let s = self.compose(&now, Some(slot))?;
        if s.server == now.server {
            return Ok(false);
        }
        self.commit(&now, s, Commit::default())?;
        Ok(true)
    }

    /// A certificate the hosting program's Site Manager issued to this machine
    /// ([`Self::set_own_site_manager`]), taken in: into the slot of that site if this
    /// machine has one (joined before), else a new one, which then names the Site
    /// Manager's address; that site made the active one. Nothing when there is none.
    pub(crate) fn take_own_issued(&self) {
        use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
        // (Not known now which site is active: at a later look.)
        if self.settings_known().is_err() {
            return;
        }
        let Some((dir, server)) = self.own_site_manager.lock_ok().clone() else {
            return;
        };
        let (ca_p, cert_p) = (dir.join(HOST_CA), dir.join(HOST_CERT));
        if !cert_p.exists() {
            return;
        }
        let r = (|| -> io::Result<String> {
            let ca = std::fs::read(&ca_p)?;
            let cert = std::fs::read(&cert_p)?;
            let id = idn_open_protocol::trust::pki::Anchor::new(ca.clone())
                .map(|a| a.ca_id().to_owned())?;
            // The slot's files and record are written by a join, a settings push and the
            // site loop under the same hold; and this runs from the Node's loop and from
            // the hosting program at once (two found no slot, and each made one). Let go
            // before the site is made the active one below (that takes it too).
            let _one_at_a_time = self.changing.lock_ok();
            let existing = self.slots().into_iter().find(|s| self.record(s).id == id);
            let slot = match &existing {
                Some(slot) => slot.clone(),
                None => self.new_slot()?,
            };
            // (Installed by a pass before that couldn't switch: not written again.)
            let d = self.slot_dir(&slot);
            let there = |f: &str, want: &[u8]| std::fs::read(d.join(f)).is_ok_and(|b| b == want);
            if there("ca.crt", &ca) && there("device.crt", &cert) {
                return Ok(slot);
            }
            if let Err(e) = idn_open_protocol::trust::install_issued(&d, &ca, &cert) {
                // (A new slot left without its site's id was made again at each try.)
                if existing.is_none() {
                    self.drop_slot(&slot);
                }
                return Err(e);
            }
            let mut rec = self.record(&slot);
            rec.id = id;
            // (A new certificate from it: a revocation of before is over.)
            rec.revoked = false;
            if rec.name.is_empty() {
                rec.name = idn_open_protocol::discovery::hostname();
            }
            self.save_record(&slot, &rec);
            Ok(slot)
        })();
        let taken = "site: this machine's certificate from the Site Manager it runs beside";
        let done = match r {
            Ok(slot) if self.settings().site.as_deref() == Some(slot.as_str()) => {
                // (Its address, if another, through the settings: else written back.)
                if !matches!(self.own_address(&slot, &server), Ok(true)) {
                    self.rebuild_member();
                }
                Ok(taken.to_owned())
            }
            Ok(slot) => self
                .own_address(&slot, &server)
                .map_err(Refusal::from)
                .and_then(|_| self.switch_site(&slot, false))
                .map(|()| format!("{taken}; its site is the active one"))
                .map_err(|e| format!("{taken}; making it the active site: {e} (tried again)")),
            Err(e) => Err(format!(
                "site: the certificate from the Site Manager this machine runs beside couldn't be taken in: {e}"
            )),
        };
        // Taken in and its site active: the certificate is done with (the CA stays: the
        // site is found by it at the next start). Else kept, and tried again at the loop's
        // next pass, the failure said once (the Site Manager issues it only as it starts;
        // gone before a switch that failed, the machine stayed in its site of before).
        static FAILED: Mutex<String> = Mutex::new(String::new());
        let mut last = FAILED.lock_ok();
        match done {
            Ok(said) => {
                let _ = std::fs::remove_file(&cert_p);
                last.clear();
                self.log(&said);
            }
            Err(said) => {
                if *last != said {
                    self.log(&said);
                    *last = said;
                }
            }
        }
    }

    /// This machine's key (its SPKI, hex), for the Site Manager it runs.
    pub fn device_spki_hex(&self) -> String {
        idn_common::hex::hex(&self.device_key.spki())
    }

    /// After a restore of the Site Manager this machine runs (the site restores
    /// itself): the certificate it issued to this machine from the
    /// restored keys, taken in, and the site joined again with it. Nothing when there is
    /// none. One that can't be taken in (a full disk) is kept, and tried again at the Node's
    /// next look. Nothing while the hosting program runs a Site Manager
    /// ([`Self::take_own_issued`] is that one's): with its folder where the Node's own would
    /// be, its site was given the Node's own Site Manager's address here and its CA taken
    /// away.
    pub fn take_host_issued(&self, dir: &std::path::Path) {
        use idn_open_protocol::backup::{HOST_CA, HOST_CERT};
        if self.has_hosted_site_manager() || self.settings_known().is_err() {
            return;
        }
        let (ca_p, cert_p) = (dir.join(HOST_CA), dir.join(HOST_CERT));
        if !cert_p.exists() {
            return;
        }
        static FAILED: Mutex<String> = Mutex::new(String::new());
        // The slot, and the site active meanwhile.
        let r = (|| -> io::Result<(String, Option<String>)> {
            let ca = std::fs::read(&ca_p)?;
            let cert = std::fs::read(&cert_p)?;
            // (As [`Self::take_own_issued`]: the slot's files and record are others' to write
            // too. Let go before the site is joined below.)
            let _one_at_a_time = self.changing.lock_ok();
            let active = self.settings().site;
            // Into the slot of the site this machine runs (§N.43): the active one when it
            // is that site's, else one remembered there, else a new one. Never another
            // site's: its certificate written over broke that membership.
            let own = |slot: &String| self.record(slot).server == OWN_SERVER;
            let known = active
                .clone()
                .filter(own)
                .or_else(|| self.slots().into_iter().find(own));
            let slot = match &known {
                Some(slot) => slot.clone(),
                None => self.new_slot()?,
            };
            let put = || -> io::Result<()> {
                idn_open_protocol::trust::install_issued(&self.slot_dir(&slot), &ca, &cert)?;
                // Its record names the restored site (a new slot's named none, so it was
                // never found and joined).
                let mut rec = self.record(&slot);
                rec.id = idn_open_protocol::trust::pki::Anchor::new(ca.clone())
                    .map(|a| a.ca_id().to_owned())
                    .unwrap_or_default();
                rec.server = OWN_SERVER.to_owned();
                if rec.name.is_empty() {
                    rec.name = idn_open_protocol::discovery::hostname();
                }
                self.keep_record(&slot, &rec)
            };
            if let Err(e) = put() {
                // (A new slot left behind would be made again at each try.)
                if known.is_none() {
                    self.drop_slot(&slot);
                }
                return Err(e);
            }
            Ok((slot, active))
        })();
        let taken = "site: restored from a backup: this machine's certificate from the restored site's keys";
        let done = match r {
            Ok((slot, active)) if active.as_deref() == Some(slot.as_str()) => {
                self.rebuild_member();
                Ok(taken.to_owned())
            }
            // In no site: the restored one made the active site, by its server, as a new
            // site here is ([`Self::create_site`]).
            Ok((_, None)) => self
                .set(Change {
                    server: Some(Some(OWN_SERVER.to_owned())),
                    ..Default::default()
                })
                .map(|()| format!("{taken}; the site joined"))
                .map_err(|e| format!("{taken}; joining it: {e}")),
            // In another site: that one stays active; the restored one is remembered.
            Ok((slot, _)) => Ok(format!(
                "{taken}, remembered ({slot}): this machine stays in its active site"
            )),
            Err(e) => Err(format!(
                "site: restored from a backup, but this machine's certificate couldn't be taken in: {e}"
            )),
        };
        // Done with only once it is taken in and its site joined: the Site Manager issues it
        // once. Until then the same failure is said once.
        let mut last = FAILED.lock_ok();
        match done {
            Ok(said) => {
                let _ = std::fs::remove_file(&cert_p);
                let _ = std::fs::remove_file(&ca_p);
                last.clear();
                self.log(&said);
            }
            Err(said) => {
                if *last != said {
                    self.log(&said);
                    *last = said;
                }
            }
        }
    }
}
