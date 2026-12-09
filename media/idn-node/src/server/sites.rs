//! Remembered sites (idn-node.md §N.43): the machine keeps its membership of several
//! sites, one active at a time, each in a folder of its own under `sites/` (a slot,
//! `site-N`, named when its join starts: the site's id is known only once it approves,
//! and the membership mustn't move while it runs). The machine's own settings are kept in
//! `own.toml`; each site's pushed values in its slot's `site.xml`, laid over them while
//! that site is active.

use super::requests::Req;
use super::*;

/// The folder of the slots, in the state directory.
pub(super) const SITES_DIR: &str = "sites";
/// A slot's membership files (the library's [`Enrollment`] keeps them in its folder).
pub(super) const MEMBERSHIP: [&str; 6] = [
    "ca.crt",
    "device.crt",
    "crl.der",
    "lan.crt",
    "options.xml",
    "options.ca",
];
/// A slot's other files: they name that site's transmitters and devices.
pub(super) const SITE_FILES: [&str; 2] = ["routes.xml", "netaudio-pool.xml"];
/// A slot's record.
const RECORD: &str = "site.xml";
/// In a slot while a membership from before remembered sites moves into it.
const MOVING: &str = "moving";
/// The machine's own settings, without any site's pushed values.
pub(super) const OWN: &str = OWN_SETTINGS_FILE;
/// The attributes of a Site Manager's settings message that aren't settings to keep.
pub(super) const NOT_KEPT: [&str; 5] = [
    "id",
    "restart",
    "update_available",
    "identify",
    SITE_SETTINGS,
];

/// Whether `v` is a slot's name (`site-1` … `site-999`).
pub(super) fn valid_slot(v: &str) -> bool {
    v.strip_prefix("site-")
        .is_some_and(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// What the Node keeps about one remembered site (`site.xml` in its slot).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SiteRecord {
    /// The site's id (the first 16 hex digits of its CA's fingerprint): empty until it
    /// approved this machine.
    pub id: String,
    /// Its name as announced, else the Site Manager's host name.
    pub name: String,
    /// Its server (Discovery Server) as set.
    pub server: String,
    /// The address it was last reached at.
    pub last_address: Option<String>,
    /// Its passphrase key (secure/1, joining without approval).
    pub psk: Option<[u8; 32]>,
    /// This machine holds the site's administrator role.
    pub admin: bool,
    /// When it was last active (Unix seconds).
    pub last_active: u64,
    /// It refused this machine's certificate.
    pub revoked: bool,
    /// The settings it pushed (idn-site-manager.md §SM.5.1), as the attributes they came as.
    pub pushed: BTreeMap<String, String>,
}

impl SiteRecord {
    fn load(dir: &Path) -> SiteRecord {
        let Ok(Some(e)) = idn_common::fsutil::load_saved(&dir.join(RECORD), |b| {
            idn_open_protocol::xml::parse(std::str::from_utf8(b).ok()?)
        }) else {
            return SiteRecord::default();
        };
        let a = |k: &str| e.attr(k).unwrap_or("").trim().to_owned();
        SiteRecord {
            id: a("id"),
            name: a("name"),
            server: a("server"),
            last_address: Some(a("last_address")).filter(|v| !v.is_empty()),
            psk: e
                .attr("psk")
                .and_then(unb64)
                .and_then(|k| k.as_slice().try_into().ok()),
            admin: e.attr("admin") == Some("true"),
            last_active: a("last_active").parse().unwrap_or(0),
            revoked: e.attr("revoked") == Some("true"),
            pushed: e
                .children_named("set")
                .filter_map(|c| Some((c.attr("k")?.to_owned(), c.attr("v")?.to_owned())))
                .collect(),
        }
    }

    fn save(&self, dir: &Path) -> io::Result<()> {
        let mut e = Element::new("idn_site")
            .with_attr("id", &self.id)
            .with_attr("name", &self.name)
            .with_attr("server", &self.server)
            .with_attr("last_address", self.last_address.as_deref().unwrap_or(""))
            .with_attr("psk", &self.psk.map(|k| b64(&k)).unwrap_or_default())
            .with_attr("admin", if self.admin { "true" } else { "false" })
            .with_attr("last_active", &self.last_active.to_string())
            .with_attr("revoked", if self.revoked { "true" } else { "false" });
        for (k, v) in &self.pushed {
            e = e.with_child(Element::new("set").with_attr("k", k).with_attr("v", v));
        }
        // (Private: it holds the passphrase key and the LAN password's hash.)
        idn_open_protocol::trust::pki::write_private(&dir.join(RECORD), e.to_xml().as_bytes())
    }

    /// Its pushed values as a Site Manager's settings message.
    fn as_message(&self) -> Element {
        let mut m = Element::new("idn_node_set");
        for (k, v) in &self.pushed {
            m = m.with_attr(k, v);
        }
        m
    }
}

/// This machine's role in a remembered site.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SiteRole {
    /// It holds the site's administrator role.
    Admin,
    /// A member.
    Member,
}

/// How a remembered site is reached (§N.43.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SiteVia {
    /// On the LAN: a server set, the trust connection to its Site Manager's authority.
    Lan,
    /// Over the link only (a token join: link addresses, no server).
    Link,
    /// Both: a server set and link addresses.
    Both,
}

impl SiteVia {
    /// Its name in `<sites>` (`lan`, `link`, `both`).
    pub fn name(self) -> &'static str {
        match self {
            SiteVia::Lan => "lan",
            SiteVia::Link => "link",
            SiteVia::Both => "both",
        }
    }
}

/// The link to the active site, when it has link addresses (§N.43.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LinkConn {
    /// Connected to its Site Manager.
    Connected,
    /// Not connected now: connecting, or waiting to try again.
    Connecting,
}

impl LinkConn {
    /// Its name in `<sites>` (`connected`, `connecting`).
    pub fn name(self) -> &'static str {
        match self {
            LinkConn::Connected => "connected",
            LinkConn::Connecting => "connecting",
        }
    }
}

/// A remembered site (§N.43), as [`NodeCore::remembered_sites`] lists it.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct RememberedSite {
    /// Its slot (`site-N`): what [`NodeCore::switch_site`] and
    /// [`NodeCore::forget_site`] take (its id or name too).
    pub slot: String,
    /// The site's id (the first 16 hex digits of its CA's fingerprint, the `site` of its
    /// tokens); empty while this machine waits to join it.
    pub id: String,
    /// Its name as announced, else the Site Manager's host name.
    pub name: String,
    /// Its server as set.
    pub server: String,
    /// The address it was last reached at.
    pub last_address: Option<String>,
    /// This machine's role in it.
    pub role: SiteRole,
    /// Active now.
    pub active: bool,
    /// Its Site Manager was found on the network at the last look.
    pub found: bool,
    /// It locked this machine (while active: switching away is refused).
    pub locked: bool,
    /// It refused this machine's certificate: only Forget is left.
    pub revoked: bool,
    /// Joined: it approved this machine (false while waiting to join).
    pub joined: bool,
    /// When it was last active (Unix seconds; 0: never yet).
    pub last_active: u64,
    /// How it is reached: on the LAN, over the link, or both.
    pub via: SiteVia,
    /// The link to it, while it is the active site and the link runs for it; `None`
    /// otherwise.
    pub link: Option<LinkConn>,
}

impl NodeCore {
    /// The folder of slot `slot`.
    pub(super) fn slot_dir(&self, slot: &str) -> PathBuf {
        self.dir.join(SITES_DIR).join(slot)
    }

    /// The slot the membership runs in now: the active site's, else the one of the site
    /// found on the network being asked.
    pub(super) fn member_slot(&self, s: &Settings) -> Option<String> {
        s.site
            .clone()
            .or_else(|| self.trial_site().and_then(|t| t.slot))
    }

    /// Where the active site's own files are (`routes.xml`, the audio pool): its slot, else
    /// the state folder (no site).
    pub(super) fn site_file(&self, name: &str) -> PathBuf {
        match self.settings().site {
            Some(slot) => self.slot_dir(&slot).join(name),
            None => self.dir.join(name),
        }
    }

    /// A new slot, made private with this machine's key in it.
    pub(super) fn new_slot(&self) -> io::Result<String> {
        // (No sweep until its record is there.)
        let _making = self.making_slot.lock_ok();
        let root = self.dir.join(SITES_DIR);
        std::fs::create_dir_all(&root)?;
        let _ = idn_common::fsutil::private_dir(&root);
        for n in 1..=999 {
            let slot = format!("site-{n}");
            let d = root.join(&slot);
            match std::fs::create_dir(&d) {
                Ok(()) => {
                    let _ = idn_common::fsutil::private_dir(&d);
                    self.slot_key(&d)?;
                    // A record at once: a slot without one is swept away.
                    SiteRecord::default().save(&d)?;
                    return Ok(slot);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("no free slot for another site"))
    }

    /// This machine's key in a slot (one key for every site: the same fingerprint), put
    /// there if missing or different.
    pub(super) fn slot_key(&self, d: &Path) -> io::Result<()> {
        let src = self.dir.join("device.key");
        let dst = d.join("device.key");
        let want = std::fs::read(&src)?;
        if std::fs::read(&dst).ok().as_deref() != Some(want.as_slice()) {
            idn_open_protocol::trust::pki::write_private(&dst, &want)?;
        }
        Ok(())
    }

    /// A slot's record; its site's id from its CA when not noted yet (just joined: the
    /// site loop notes it within 2 s).
    pub(super) fn record(&self, slot: &str) -> SiteRecord {
        let d = self.slot_dir(slot);
        let mut r = SiteRecord::load(&d);
        if r.id.is_empty()
            && let Some(id) = slot_ca_id(&d)
        {
            r.id = id;
        }
        r
    }

    pub(super) fn save_record(&self, slot: &str, r: &SiteRecord) {
        if let Err(e) = r.save(&self.slot_dir(slot)) {
            self.log(&format!("sites: keeping {slot}'s record: {e}"));
        }
    }

    /// The slots there are, in order.
    pub(super) fn slots(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join(SITES_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter(|n| valid_slot(n))
            .collect();
        v.sort_by_key(|n| n[5..].parse::<u32>().unwrap_or(0));
        v
    }

    /// A slot's site has approved this machine (its certificate is there).
    pub(super) fn slot_joined(&self, slot: &str) -> bool {
        let d = self.slot_dir(slot);
        d.join("ca.crt").exists() && d.join("device.crt").exists()
    }

    /// Deletes a slot and everything in it.
    pub(super) fn drop_slot(&self, slot: &str) {
        if !valid_slot(slot) {
            return;
        }
        // (The membership that ran there may write a last file as it ends, and the
        // removal then fails on a folder no longer empty: again, briefly; what is still
        // left the site loop sweeps, `sweep_slots`.)
        let d = self.slot_dir(slot);
        for _ in 0..5 {
            if std::fs::remove_dir_all(&d).is_ok() || !d.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Slots left with no record (one removed while its membership still wrote) and
    /// neither active nor being joined: deleted.
    pub(super) fn sweep_slots(&self) {
        let _making = self.making_slot.lock_ok();
        let s = self.settings();
        let trial = self.trial_site().and_then(|t| t.slot);
        for slot in self.slots() {
            if s.site.as_deref() == Some(slot.as_str()) || trial.as_deref() == Some(slot.as_str()) {
                continue;
            }
            if !self.slot_dir(&slot).join(RECORD).exists() {
                self.drop_slot(&slot);
            }
        }
    }

    /// The machine's own settings (without any site's pushed values).
    pub(super) fn own_settings(&self) -> Settings {
        let p = self.dir.join(OWN);
        if p.exists() {
            let mut s = Settings::load(&p);
            s.server = None;
            s.site = None;
            return s;
        }
        let mut s = self.settings();
        if s.site.is_some() {
            s.psk = None;
        }
        s.server = None;
        s.site = None;
        s
    }

    pub(super) fn save_own(&self, s: &Settings) -> io::Result<()> {
        let mut s = s.clone();
        s.server = None;
        s.site = None;
        s.saved_ports = None;
        s.save(&self.dir.join(OWN))
    }

    /// The settings for `slot` active (or none): the machine's own with that site's
    /// pushed values over them; the ports and services switched for now as they are.
    pub(super) fn compose(&self, now: &Settings, slot: Option<&str>) -> Settings {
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
            if !r.pushed.is_empty() {
                let c = super::setting::change_from_message(&r.as_message());
                match Prepared::new(c, &s).and_then(|p| apply_to(&mut s, &p).map(|_| ())) {
                    Ok(()) => {}
                    Err(e) => self.log(&format!("sites: {slot}'s settings: {e}")),
                }
            }
        }
        s
    }

    /// Keeps the settings a Site Manager pushed for its site (§N.43.1): laid over the
    /// machine's own again whenever that site is active.
    pub(super) fn keep_pushed(&self, m: &Element) {
        let Some(slot) = self.settings().site else {
            return;
        };
        let mut r = self.record(&slot);
        let before = r.pushed.clone();
        for (k, v) in &m.attrs {
            if NOT_KEPT.contains(&k.as_str()) {
                continue;
            }
            // A service switched off or on replaces the other.
            match k.as_str() {
                "service_on" => {
                    r.pushed.retain(|k2, v2| !(k2 == "service_off" && v2 == v));
                }
                "service_off" => {
                    r.pushed.retain(|k2, v2| !(k2 == "service_on" && v2 == v));
                }
                _ => {}
            }
            r.pushed.insert(k.clone(), v.clone());
        }
        if r.pushed != before {
            self.save_record(&slot, &r);
        }
    }

    /// A change made on this machine: the active site's pushed values for those keys go
    /// (the latest change wins, §N.43.1).
    pub(super) fn drop_pushed(&self, keys: &[String]) {
        let Some(slot) = self.settings().site else {
            return;
        };
        let mut r = self.record(&slot);
        let n = r.pushed.len();
        r.pushed.retain(|k, _| !keys.iter().any(|x| x == k));
        if r.pushed.len() != n {
            self.save_record(&slot, &r);
        }
    }

    /// The remembered sites, in slot order.
    pub fn remembered_sites(&self) -> Vec<RememberedSite> {
        let s = self.settings();
        let found = self.sites_seen.lock_ok().clone();
        let locked = self.site_locked();
        let link = self.link_now();
        // The link runs in this Node (the service's, or a user's given `--api-listen`;
        // a user's Node otherwise runs none).
        let link_runs = self.link_state.lock_ok().is_some();
        self.slots()
            .into_iter()
            .map(|slot| {
                let r = self.record(&slot);
                let active = s.site.as_deref() == Some(slot.as_str());
                // Reached over the link: a membership joined over it (its link file), or
                // one joined on the LAN that was told the link's addresses, when this Node
                // runs the link (else that membership is the LAN's only: told the
                // addresses, nothing uses them).
                let has_link = crate::link::sites::has_link_file(&self.slot_dir(&slot))
                    || (link_runs
                        && r.pushed
                            .get(LINK_URLS)
                            .is_some_and(|v| !v.trim().is_empty()));
                RememberedSite {
                    via: match (!r.server.is_empty(), has_link) {
                        (true, true) => SiteVia::Both,
                        (false, true) => SiteVia::Link,
                        _ => SiteVia::Lan,
                    },
                    link: link.as_ref().filter(|l| active && l.slot == slot).map(|l| {
                        if l.connected {
                            LinkConn::Connected
                        } else {
                            LinkConn::Connecting
                        }
                    }),
                    found: !r.id.is_empty() && found.contains(&r.id),
                    locked: active && locked,
                    joined: self.slot_joined(&slot),
                    role: if r.admin {
                        SiteRole::Admin
                    } else {
                        SiteRole::Member
                    },
                    name: if r.name.is_empty() {
                        host_of(&r.server)
                    } else {
                        r.name
                    },
                    id: r.id,
                    server: r.server,
                    last_address: r.last_address,
                    active,
                    revoked: r.revoked,
                    last_active: r.last_active,
                    slot,
                }
            })
            .collect()
    }

    /// The remembered sites as `<sites>` (status, IPC `sites`).
    pub fn sites_element(&self) -> Element {
        let s = self.settings();
        let on = match self.auto_switch_override.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => s.sites.auto_switch,
        };
        let mut e = Element::new("sites")
            .with_attr("auto_switch", if on { "on" } else { "off" })
            .with_attr("switch_after", &s.sites.switch_after.to_string())
            .with_attr("max", &s.sites.max.to_string());
        let tf = |b: bool| if b { "true" } else { "false" };
        for (app, why) in self.site_holds.lock_ok().values() {
            e = e.with_child(
                Element::new("hold")
                    .with_attr("app", app)
                    .with_attr("reason", why),
            );
        }
        for x in self.remembered_sites() {
            e = e.with_child(
                Element::new("site")
                    .with_attr("slot", &x.slot)
                    .with_attr("id", &x.id)
                    .with_attr("name", &x.name)
                    .with_attr("server", &x.server)
                    .with_attr("last_address", x.last_address.as_deref().unwrap_or(""))
                    .with_attr(
                        "role",
                        match x.role {
                            SiteRole::Admin => "admin",
                            SiteRole::Member => "member",
                        },
                    )
                    .with_attr("active", tf(x.active))
                    .with_attr("found", tf(x.found))
                    .with_attr("locked", tf(x.locked))
                    .with_attr("revoked", tf(x.revoked))
                    .with_attr("joined", tf(x.joined))
                    .with_attr("last_active", &x.last_active.to_string())
                    .with_attr("via", x.via.name())
                    .with_attr("link", x.link.map(LinkConn::name).unwrap_or("")),
            );
        }
        e
    }

    /// A slot by its name, its site's id (or the id's start, 4 characters at least) or its
    /// name.
    pub(super) fn find_slot(&self, which: &str) -> Option<String> {
        let w = which.trim();
        if w.is_empty() {
            return None;
        }
        let all = self.remembered_sites();
        all.iter()
            .find(|x| x.slot == w)
            .or_else(|| all.iter().find(|x| !x.id.is_empty() && x.id == w))
            .or_else(|| {
                let m: Vec<_> = all
                    .iter()
                    .filter(|x| w.len() >= 4 && x.id.starts_with(w))
                    .collect();
                (m.len() == 1).then(|| m[0])
            })
            .or_else(|| {
                let m: Vec<_> = all
                    .iter()
                    .filter(|x| x.name.eq_ignore_ascii_case(w))
                    .collect();
                (m.len() == 1).then(|| m[0])
            })
            .map(|x| x.slot.clone())
    }

    /// The slot of a remembered site at `server` (as set, or as last reached).
    fn slot_at(&self, server: &str) -> Option<String> {
        let host = host_of(server);
        self.slots().into_iter().find(|slot| {
            let r = self.record(slot);
            r.server.eq_ignore_ascii_case(server)
                || (!r.server.is_empty()
                    && host_of(&r.server).eq_ignore_ascii_case(&host)
                    && port_of(&r.server) == port_of(server))
                || r.last_address
                    .as_deref()
                    .is_some_and(|a| a == host && port_of(&r.server) == port_of(server))
        })
    }

    /// The joined, unrevoked sites remembered (the limit counts them).
    fn joined_count(&self) -> usize {
        self.slots()
            .iter()
            .filter(|s| self.slot_joined(s) && !self.record(s).revoked)
            .count()
    }

    /// The settings with `server` set (from a change of settings, `changing` held): a
    /// remembered site there is switched to, a new one gets a slot of its own and the
    /// active site is kept remembered (§N.43.2); `None` leaves every site inactive. The
    /// slot left (an unfinished join) is let go by the caller once the change is saved
    /// ([`Self::let_go_unjoined`]): a change that fails after this kept it. With the
    /// settings, the slot made here, if one was (for the caller to drop if the change
    /// fails after this: only that one, not a slot made meanwhile by someone else).
    pub(super) fn settings_for_server(
        &self,
        now: &Settings,
        server: Option<String>,
    ) -> io::Result<(Settings, Option<String>)> {
        let server = server
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        if server == now.server {
            return Ok((now.clone(), None));
        }
        self.tag_crashes();
        let Some(server) = server else {
            // No site, by choice: the auto-switch doesn't undo it while the Node runs
            // (§N.43.2: "leaves every site inactive"; bug run 2026-12-02).
            self.pause_auto_switch();
            return Ok((self.compose(now, None), None));
        };
        if let Some(slot) = self.slot_at(&server) {
            if self.record(&slot).revoked {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "that site revoked this machine: forget it first, then join it again",
                ));
            }
            return Ok((self.compose(now, Some(&slot)), None));
        }
        if self.joined_count() >= now.sites.max as usize {
            self.problem_events.emit(
                "too_many_sites",
                "warning",
                &format!(
                    "this machine remembers {} sites already: forget one to join another",
                    now.sites.max
                ),
                serde_json::json!({"max": now.sites.max}),
            );
            return Err(idn_common::err::invalid_input(format!(
                "too_many_sites: this machine remembers {} sites already; forget one first",
                now.sites.max
            )));
        }
        let slot = self.new_slot()?;
        let r = SiteRecord {
            server: server.clone(),
            name: host_of(&server),
            ..Default::default()
        };
        if let Err(e) = r.save(&self.slot_dir(&slot)) {
            self.drop_slot(&slot);
            return Err(e);
        }
        let mut s = self.compose(now, Some(&slot));
        // (A passphrase of the machine's own, set before any site, goes with the first.)
        if now.site.is_none() && s.psk.is_none() {
            s.psk = now.psk;
        }
        Ok((s, Some(slot)))
    }

    /// A slot left behind without its site's approval (a join that never finished) goes.
    /// Not a site that approved once and revoked this machine (its certificate gone, its
    /// record kept: shown as revoked, forgotten by hand; bug run 2026-12-02).
    pub(super) fn let_go_unjoined(&self, slot: Option<&str>) {
        if let Some(slot) = slot
            && !self.slot_joined(slot)
        {
            let r = self.record(slot);
            if r.revoked || !r.id.is_empty() {
                return;
            }
            self.drop_slot(slot);
        }
    }

    /// The auto-switch waits until the active site has been connected and lost again (a
    /// choice by hand; no site by choice: until the next start).
    pub(super) fn pause_auto_switch(&self) {
        self.auto_paused.store(true, Ordering::Relaxed);
        // Counted as lost already: the next turn out of reach doesn't end the pause.
        self.auto_lost.store(true, Ordering::Relaxed);
    }

    /// Makes `which` (a slot, site id or name) the active site (§N.43.2): by hand, or by
    /// the auto-switch (`auto`).
    pub fn switch_site(&self, which: &str, auto: bool) -> Result<(), String> {
        let slot = self
            .find_slot(which)
            .ok_or_else(|| format!("no remembered site {which:?}"))?;
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        if now.site.as_deref() == Some(slot.as_str()) {
            return Ok(());
        }
        if self.site_locked() {
            return Err("this machine is locked by its site: its Site Manager lets it go".into());
        }
        // A hold that came while the network was searched (bug run 2026-12-02).
        if auto && !self.site_holds.lock_ok().is_empty() {
            return Err("a program holds the auto-switch back".into());
        }
        if now.server.as_deref() == Some(site_here::OWN_SERVER) && now.sitemanager.on {
            return Err("this machine runs its site's Site Manager: turn that off first".into());
        }
        let r = self.record(&slot);
        if r.revoked {
            return Err("that site revoked this machine: forget it, then join it again".into());
        }
        if !self.slot_joined(&slot) {
            return Err("that site hasn't approved this machine yet".into());
        }
        self.tag_crashes();
        let from = now.site.clone().map(|s| self.record(&s));
        self.let_go_unjoined(now.site.as_deref());
        let s = self.compose(&now, Some(&slot));
        self.put_settings(&now, s)
            .map_err(|e| format!("saving: {e}"))?;
        if !auto {
            // Until the site chosen has been connected and lost again (§N.43.2): not the
            // next turn it isn't connected yet (bug run 2026-12-02).
            self.pause_auto_switch();
        }
        let name = |r: &SiteRecord| {
            if r.name.is_empty() {
                host_of(&r.server)
            } else {
                r.name.clone()
            }
        };
        let text = format!(
            "switched to the site {}{}",
            name(&r),
            if auto {
                " (its Site Manager found, the other not)"
            } else {
                ""
            }
        );
        self.log(&format!("sites: {text}"));
        self.problem_events.emit(
            "site_switched",
            "info",
            &text,
            serde_json::json!({
                "from": from.as_ref().map(|r| r.id.clone()),
                "from_name": from.as_ref().map(name),
                "to": r.id,
                "to_name": name(&r),
                "why": if auto { "auto" } else { "hand" },
            }),
        );
        Ok(())
    }

    /// Puts composed settings in place (`changing` held): saved, then the membership, the
    /// clock and the services follow.
    fn put_settings(&self, before: &Settings, s: Settings) -> io::Result<()> {
        {
            let mut held = self.settings.lock_ok();
            s.save(&self.dir.join(SETTINGS_FILE))?;
            *held = s.clone();
        }
        // A join in progress ends: its slot goes unless it is the one made active.
        if let Some(t) = self.trial_site.lock_ok().take()
            && let Some(slot) = t.slot
            && s.site.as_deref() != Some(slot.as_str())
        {
            self.let_go_unjoined(Some(&slot));
        }
        *self.routes.lock_ok() = RouteTable::load(&self.site_file("routes.xml"));
        self.apply_library();
        self.rebuild_member(None);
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

    /// Forgets a remembered site that isn't active (§N.43.3): its folder deleted; the site
    /// isn't told.
    pub fn forget_site(&self, which: &str) -> Result<(), String> {
        let slot = self
            .find_slot(which)
            .ok_or_else(|| format!("no remembered site {which:?}"))?;
        let _one_at_a_time = self.changing.lock_ok();
        if self.settings().site.as_deref() == Some(slot.as_str()) {
            return Err("that site is active: leave it instead".into());
        }
        let r = self.record(&slot);
        self.drop_slot(&slot);
        self.log(&format!(
            "sites: forgot the site {} ({})",
            if r.name.is_empty() {
                &r.server
            } else {
                &r.name
            },
            if r.id.is_empty() { "not joined" } else { &r.id }
        ));
        let _ = self.events.send(self.identity().to_xml());
        Ok(())
    }

    /// Each round of the site loop: the active site's record kept up to date (its id once
    /// it approved, its name, this machine's role, where it was reached, when it was last
    /// active), an older slot of the same site dropped, a revocation noted.
    pub(super) fn settle_site(&self) {
        // Not while the settings change: they and the membership are put in place one
        // after the other, and a round between them paired one site's enrollment with
        // another's slot (bug run 2026-12-02). A busy round is skipped.
        let Ok(_one_at_a_time) = self.changing.try_lock() else {
            return;
        };
        self.sweep_slots();
        // Any slot joined whose id isn't noted yet (active too briefly): from its CA.
        for other in self.slots() {
            let d = self.slot_dir(&other);
            let mut r = SiteRecord::load(&d);
            if r.id.is_empty()
                && d.join(RECORD).exists()
                && let Some(id) = slot_ca_id(&d)
            {
                r.id = id;
                self.save_record(&other, &r);
            }
        }
        let s = self.settings();
        let Some(slot) = s.site.clone() else { return };
        let Some(e) = self.enrollment() else { return };
        // (As kept: an id not noted yet is noted here, with the older slots of that site.)
        let mut r = SiteRecord::load(&self.slot_dir(&slot));
        let before = r.clone();
        let state = e.state();
        // Revoked, or refused once it was a member (its certificate gone, a new join
        // denied): the same for a remembered site.
        if matches!(state, TrustState::Revoked)
            || (matches!(state, TrustState::Denied) && !r.id.is_empty())
        {
            if !r.revoked {
                r.revoked = true;
                self.problem_events.emit(
                    "site_revoked",
                    "warning",
                    &format!(
                        "the site {} revoked this machine",
                        if r.name.is_empty() {
                            &r.server
                        } else {
                            &r.name
                        }
                    ),
                    serde_json::json!({"site": r.id, "server": r.server}),
                );
            }
        } else if let Some(id) = e.ca_id() {
            r.id = id.clone();
            // The same site in an older slot (joined again by another address): one slot
            // per site, its pushed values carried over when this one has none. (Every
            // round: the id may have been noted from the CA above already, which skipped
            // this; bug run 2026-12-02.)
            for other in self.slots() {
                if other != slot && self.record(&other).id == id {
                    let o = self.record(&other);
                    if r.pushed.is_empty() {
                        r.pushed = o.pushed;
                    }
                    self.drop_slot(&other);
                }
            }
            if let Some(c) = e.creds()
                && let Ok(i) = c.anchor.verify_with(&c.cert_der, false)
            {
                r.admin = i.admin;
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
                r.revoked = false;
                let now = idn_common::epoch::secs();
                if now.saturating_sub(r.last_active) >= 60 {
                    r.last_active = now;
                }
                if let Ok(a) = idn_open_protocol::discovery::ds::server_addr(&r.server) {
                    r.last_address = Some(a.ip().to_string());
                }
            }
        }
        if r.name.is_empty() {
            r.name = self
                .trial_site()
                .map(|t| t.name)
                .unwrap_or_else(|| host_of(&r.server));
        }
        if let Some(server) = s.server.as_ref()
            && r.server != *server
        {
            r.server = server.clone();
        }
        if r.psk != s.psk {
            r.psk = s.psk;
        }
        if r != before {
            self.save_record(&slot, &r);
        }
    }

    /// The auto-switch's turn (§N.43.2), from the site loop: with the active site out of
    /// reach for `sites.switch_after` (20 s just after the start) or no site active, the
    /// network is looked at every 30 s; exactly one other remembered site found is
    /// switched to.
    pub(super) fn auto_switch_turn(
        &self,
        next_look: &mut Instant,
        unreachable: &mut Option<Instant>,
    ) {
        let s = self.settings();
        let on = match self.auto_switch_override.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => s.sites.auto_switch,
        };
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
        if !on
            || !self.site_holds.lock_ok().is_empty()
            || self.auto_paused.load(Ordering::Relaxed)
            || since.elapsed() < wait
            || Instant::now() < *next_look
            || self.site_locked()
            || (s.server.as_deref() == Some(site_here::OWN_SERVER) && s.sitemanager.on)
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
        // The active site's own Site Manager on the network: not lost, no switch.
        if let Some(active) = s.site.as_deref() {
            let id = self.record(active).id;
            if !id.is_empty() && found.iter().any(|f| f.ca.starts_with(&id)) {
                return;
            }
        }
        let hits: Vec<&(String, String)> = others
            .iter()
            .filter(|(_, id)| found.iter().any(|f| f.ca.starts_with(id.as_str())))
            .collect();
        match hits.as_slice() {
            [(slot, _)] => {
                if let Err(e) = self.switch_site(slot, true) {
                    self.log(&format!("sites: switching by itself: {e}"));
                }
            }
            [] => {}
            many => self.log(&format!(
                "sites: {} remembered sites found on the network; choose one",
                many.len()
            )),
        }
    }

    /// Notes the sites found on the network (for the list's `found`).
    pub(super) fn note_seen(&self, found: &[idn_open_protocol::discovery::site::SiteInfo]) {
        *self.sites_seen.lock_ok() = found
            .iter()
            .map(|f| f.ca.chars().take(16).collect())
            .collect();
        *self.sites_seen_list.lock_ok() = found.to_vec();
    }

    /// A connected program holds the auto-switch back (§N.43.5) while its connection
    /// lasts, or lets go: `reason` is shown with it (the panel, `idn-node sites`).
    /// Switching by hand still works.
    pub(super) fn site_hold(&self, cid: u64, app: &str, on: bool, reason: &str) {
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
    pub(super) fn release_site_hold(&self, cid: u64) {
        let gone = self.site_holds.lock_ok().remove(&cid);
        if let Some((app, _)) = gone {
            self.log(&format!(
                "sites: {app} disconnected: its hold on the auto-switch ends"
            ));
        }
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

    /// Remembered sites (§N.43), listed.
    pub(super) fn req_sites(&self, rq: &Req<'_>) -> Element {
        self.sites_element().with_attr("id", &rq.id)
    }

    /// Remembered sites (§N.43): one made active, or forgotten. As leaving: while
    /// programs need approval, only root or an elevated administrator.
    pub(super) fn req_site_switch_or_forget(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        if self.settings().approve_programs
            && !self.clients.lock_ok().get(&cid).is_some_and(|c| c.admin)
        {
            return rq.error(
                "denied",
                "switching or forgetting sites is done from the panel, or as root / an elevated administrator",
            );
        }
        let which = m.attr("site").unwrap_or("");
        let r = if m.name == "site_switch" {
            self.switch_site(which, false)
        } else {
            self.forget_site(which)
        };
        match r {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("bad", &e),
        }
    }

    /// A program holds the auto-switch back while connected (§N.43.5).
    /// (Under the clients' lock: a program that disconnected while this waited is
    /// gone from them, and its hold never set; set after the disconnect's release it
    /// stayed for good. `on`: true/1/yes/on, anything else lets go.)
    pub(super) fn req_site_hold(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let clients = self.clients.lock_ok();
        let Some(app) = clients.get(&cid).map(|c| c.app.clone()) else {
            return rq.error("bad", "this program is disconnecting");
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

/// The link's sites (idn-node.md §N.43, §N.44): the active slot read for the link, a
/// token join kept in a slot and made active, the slot's revocation list kept, and
/// leaving. One key for the machine (`device.key` in the Node's state).
impl crate::link::sites::SiteStore for NodeCore {
    fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
        &self.device_key
    }

    fn active(&self) -> Option<crate::link::sites::LinkSite> {
        let slot = self.settings().site?;
        let r = self.record(&slot);
        if r.revoked {
            return None;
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

    fn set_token_join(&self, f: crate::link::sites::TokenJoin) {
        *self.token_join.lock_ok() = Some(f);
    }

    fn set_pushed_settings(&self, f: crate::link::sites::PushedSettings) {
        *self.pushed_settings.lock_ok() = Some(f);
    }

    fn node_status(&self) -> Option<serde_json::Value> {
        // (Made outside the lock: the status takes the Node's own.)
        let f = self.status_json.lock_ok().clone()?;
        Some(f())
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
            .ok_or_else(|| io::Error::other("the Node is stopping"))?;
        me.do_command(c).map(drop).map_err(io::Error::other)
    }
}

/// The pushed setting that gives a slot joined on the LAN its link addresses.
pub(super) const LINK_URLS: &str = "link_urls";

/// The Site Manager's message value carrying this machine's settings over the trust
/// connection (§N.45): the link's `idn.config` less what the trust connection carries
/// itself. Taken, not kept as a setting.
pub(super) const SITE_SETTINGS: &str = "site_settings";

impl NodeCore {
    /// Hands settings the Site Manager pushed over the trust connection (or `{}`: the
    /// site's are gone) to the link's modules, as the link's are; `false` while the
    /// link's modules aren't running.
    pub(super) fn take_site_settings(&self, cfg: serde_json::Value) -> bool {
        let f = self.pushed_settings.lock_ok().clone();
        f.map(|f| f(cfg)).is_some()
    }

    /// Whether a token join may go ahead (asked before the token is used, and again
    /// before its result is kept): not on a machine its site locked (its Site Manager
    /// lets it go), nor on one that runs its site's Site Manager.
    pub(crate) fn may_join_by_token(&self) -> Result<(), String> {
        if self.site_locked() {
            return Err(
                "this machine is locked by its site: its Site Manager lets it go first".into(),
            );
        }
        let s = self.settings();
        if s.server.as_deref() == Some(site_here::OWN_SERVER) && s.sitemanager.on {
            return Err("this machine runs its site's Site Manager: turn that off first".into());
        }
        Ok(())
    }

    /// Whether a site whose CA has the fingerprint `ca_hex` (its SPKI's SHA-256, hex: a
    /// token's) may be joined by token without going over `sites.max`: one remembered
    /// already takes its own slot again. Asked before the token is used (the Site Manager
    /// spends it and enrols the machine at once); [`Self::join_by_token`] checks again
    /// under the settings lock.
    pub(crate) fn room_for_site(&self, ca_hex: &str) -> io::Result<()> {
        let id = ca_hex.get(..16).unwrap_or(ca_hex).to_ascii_lowercase();
        let known = self.slots().into_iter().any(|x| {
            let r = self.record(&x);
            r.id == id
                || (r.id.is_empty()
                    && slot_ca_id(&self.slot_dir(&x)).as_deref() == Some(id.as_str()))
        });
        let max = self.settings().sites.max;
        if known || self.joined_count() < max as usize {
            return Ok(());
        }
        Err(idn_common::err::invalid_input(format!(
            "too_many_sites: this machine remembers {max} sites already; forget one first"
        )))
    }

    /// A token join (§N.43, idn-site-manager.md §SM.4.4): kept in the slot this machine has for that site (one
    /// joined on the LAN gets the link's addresses beside its membership), else in a new
    /// slot, then made the active site. The site active before stays remembered.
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
                        return Err(idn_common::err::invalid_input(format!(
                            "too_many_sites: this machine remembers {} sites already; forget one first",
                            s.sites.max
                        )));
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
            r.revoked = false;
            r.last_active = idn_common::epoch::secs();
            self.save_record(&slot, &r);
            slot
        };
        self.log(&format!("sites: joined a site by token, kept as {slot}"));
        self.switch_site(&slot, false).map_err(|e| {
            io::Error::other(format!(
                "joined the site (remembered as {slot}), but it couldn't be made active: {e}"
            ))
        })?;
        let _ = self.events.send(self.identity().to_xml());
        Ok(slot)
    }

    /// The active site is reached by the link only (a token join: no server on the LAN).
    pub(super) fn link_only_site(&self, s: &Settings) -> bool {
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

    /// Joins the site an `IDNJ1-…` token names, through the link (the one join, §N.46:
    /// a join code goes to [`NodeCore::join_code`]).
    pub(crate) fn join_token(&self, token: &str) -> Result<(), String> {
        let f = self
            .token_join
            .lock_ok()
            .clone()
            .ok_or("the link isn't running: a token join needs it")?;
        match f(token) {
            Some(r) => r.map_err(|e| e.to_string()),
            None => Err("the link isn't running: a token join needs it".into()),
        }
    }

    /// Joins a site by a join code or an `IDNJ1-…` token, whichever `what` is.
    pub(crate) fn join_any(&self, what: &str) -> Result<(), String> {
        let what = what.trim();
        if what.starts_with("IDNJ1-") {
            self.join_token(what)
        } else {
            self.join_code(what)
        }
    }

    /// Makes the status the panel gives the one the local API answers (the panel, as
    /// it starts).
    pub(crate) fn set_status_json(&self, f: StatusJson) {
        *self.status_json.lock_ok() = Some(f);
    }

    /// The link to the active site is connected now.
    pub(super) fn link_connected(&self, s: &Settings) -> bool {
        s.site.as_deref().is_some_and(|slot| {
            self.link_now()
                .is_some_and(|l| l.connected && l.slot == slot)
        })
    }

    /// The active site, reached over the link only, found on the network (§N.11.4,
    /// §N.43.1): its Site Manager's address is kept in its slot and the trust connection
    /// opened with the certificate the token join brought (the same site CA): no request
    /// to join, nothing for the Site Manager to approve. The link stays as it is. Exactly
    /// one site found with the active site's id; true when it was taken.
    pub(super) fn adopt_lan(&self, found: &[idn_open_protocol::discovery::site::SiteInfo]) -> bool {
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        if !self.link_only_site(&now) {
            return false;
        }
        let Some(slot) = now.site.clone() else {
            return false;
        };
        let mut r = self.record(&slot);
        if r.revoked || r.id.is_empty() || !self.slot_joined(&slot) {
            return false;
        }
        let hits: Vec<_> = found
            .iter()
            .filter(|f| f.ca.starts_with(r.id.as_str()))
            .collect();
        let [f] = hits.as_slice() else {
            return false;
        };
        r.server = f.server();
        r.last_address = Some(f.addr.to_string());
        if let Err(e) = r.save(&self.slot_dir(&slot)) {
            self.log(&format!("sites: keeping {slot}'s address on the LAN: {e}"));
            return false;
        }
        let s = self.compose(&now, Some(&slot));
        if let Err(e) = self.put_settings(&now, s) {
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

    /// Whether a site found on the network (its CA's fingerprint `ca`) is one this
    /// machine remembers already, joined or waiting (it is never asked to join again).
    pub(super) fn remembers_ca(&self, ca: &str) -> bool {
        self.slots().iter().any(|slot| {
            let id = self.record(slot).id;
            !id.is_empty() && ca.starts_with(id.as_str())
        })
    }
}

/// The host of a link address (`idn://HOST:PORT`, `wss://HOST/path`).
fn url_host(u: &str) -> String {
    let rest = u.split_once("://").map_or(u, |(_, r)| r);
    host_of(rest.split('/').next().unwrap_or(rest))
}

/// At the start, before the Node runs: a state folder from before remembered sites (its
/// membership's files beside `node.toml`) moves into a slot, and the machine's own
/// settings are kept apart (`own.toml`) from then on (§N.43.4).
pub(super) fn move_to_slots(dir: &Path, s: &mut Settings) -> io::Result<()> {
    let flat = MEMBERSHIP.iter().any(|f| dir.join(f).exists());
    if s.site.is_none() && s.server.is_some() {
        let root = dir.join(SITES_DIR);
        std::fs::create_dir_all(&root)?;
        let _ = idn_common::fsutil::private_dir(&root);
        // A move cut short (the files moved, node.toml not saved yet): its slot, found by
        // the mark written first, finished rather than a second one made and the first
        // swept with its certificates (bug run 2026-12-02).
        let started = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| valid_slot(n) && root.join(n).join(MOVING).exists());
        let slot = match started {
            Some(n) => n,
            None => (1..=999)
                .map(|n| format!("site-{n}"))
                .find(|n| !root.join(n).exists())
                .ok_or_else(|| io::Error::other("no free slot"))?,
        };
        let d = root.join(&slot);
        if !d.exists() {
            std::fs::create_dir(&d)?;
            let _ = idn_common::fsutil::private_dir(&d);
            std::fs::write(d.join(MOVING), b"")?;
        }
        for f in MEMBERSHIP.iter().chain(SITE_FILES.iter()) {
            let from = dir.join(f);
            if from.exists() {
                std::fs::rename(&from, d.join(f))?;
            }
        }
        if let Ok(k) = std::fs::read(dir.join("device.key")) {
            idn_open_protocol::trust::pki::write_private(&d.join("device.key"), &k)?;
        }
        let id = slot_ca_id(&d).unwrap_or_default();
        let server = s.server.clone().unwrap_or_default();
        SiteRecord {
            id,
            name: host_of(&server),
            server,
            psk: s.psk,
            last_active: idn_common::epoch::secs(),
            ..Default::default()
        }
        .save(&d)?;
        s.site = Some(slot);
        s.save(&dir.join(SETTINGS_FILE))?;
        let _ = std::fs::remove_file(d.join(MOVING));
    } else if flat && s.server.is_none() {
        // A site's files left with no site set (left before, or from a test): gone, as a
        // leave would have.
        for f in MEMBERSHIP {
            let _ = std::fs::remove_file(dir.join(f));
        }
    }
    if !dir.join(OWN).exists() {
        let mut own = s.clone();
        if own.site.is_some() {
            own.psk = None;
        }
        own.server = None;
        own.site = None;
        own.saved_ports = None;
        // A site's lock is that site's, not the machine's own: kept in own.toml it locked
        // every later site (§N.43.3; bug run 2026-12-02).
        own.site_lock = false;
        own.panel_site_only = false;
        own.save(&dir.join(OWN))?;
    }
    Ok(())
}

/// The id of the site whose CA a slot holds.
fn slot_ca_id(d: &Path) -> Option<String> {
    let ca = std::fs::read(d.join("ca.crt")).ok()?;
    let a = idn_open_protocol::trust::pki::Anchor::new(ca).ok()?;
    Some(a.ca_id().to_owned())
}

/// The host part of `HOST[:PORT]`.
pub(super) fn host_of(server: &str) -> String {
    idn_open_protocol::web::split_host(server).0.to_owned()
}

fn port_of(server: &str) -> u16 {
    idn_open_protocol::web::split_host(server)
        .1
        .unwrap_or(idn_open_protocol::discovery::ds::DEFAULT_PORT)
}
