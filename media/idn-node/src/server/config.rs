//! The machine settings' types: the settings, program rules and approval, the site clock,
//! and a change of settings.

use super::*;

/// The machine settings (§N.1), kept in `node.toml` in the state directory (readable by
/// the service only: it holds the passphrase).
#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    /// The device name (default: the host name).
    pub name: String,
    /// The name was set on purpose (here, by a program, by the site), not the host name for
    /// want of one: only such a name takes the place of the one the machine has at its site.
    /// In the document as the name itself: there only when set.
    pub name_set: bool,
    /// The Discovery Server hosting the site authority, if any.
    pub server: Option<String>,
    /// The remembered site active now (§N.43): its id (the first 16 hex digits of its CA's
    /// fingerprint), its folder `sites/<id>/`. `None` with a server set: a site being
    /// joined (`sites/joining/`), not known yet.
    pub site: Option<String>,
    /// The network interface programs should use (an IPv4 address), if chosen.
    pub interface: Option<String>,
    /// The site passphrase, stretched ([`SiteKey::psk`]): `secure/1`, and joining
    /// without approval. The passphrase itself is never stored.
    pub psk: Option<[u8; 32]>,
    /// "Require encryption" for the machine's programs.
    pub require: bool,
    /// The panel's port on 127.0.0.1.
    pub panel_port: u16,
    /// The panel and LAN panel ports as `node.toml` has them, while a command line's
    /// override is in effect: saved instead of the override (any settings change made
    /// that run's ports permanent).
    pub saved_ports: Option<(u16, u16)>,
    /// The LAN panel's password, as an Argon2id hash; `None`: the LAN panel is off
    /// (§N.11.3).
    pub lan_password: Option<String>,
    /// Look for a Site Manager on the LAN when no server is set (§N.11.4).
    pub auto_site: bool,
    /// The LAN panel's port (§N.11.3).
    pub lan_port: u16,
    /// The machine's video settings for its programs (§N.13).
    pub video: VideoSettings,
    /// This computer's sound bridges, run by the session agent (§N.14).
    pub audio: AudioBridges,
    /// Its screens and webcams as IDN sources, run the same way (R.19).
    pub capture: CaptureBridges,
    /// The site link to another location, run by the Node service (R.18).
    pub sitelink: SiteLinkSetting,
    /// AES67 streams to and from IDN, run by the Node service (§N.14.5).
    pub aes67: Aes67Bridges,
    /// Listening on phones, run by the Node service (§N.19).
    pub listen: ListenSetting,
    /// IDN Data, run by the Node service (§N.24).
    pub data: DataSetting,
    /// Open Media Transport bridges, run by the Node service (§N.27).
    pub omt: OmtBridges,
    /// Live captions, run by the Node service (§N.28).
    pub captions: CaptionsSetting,
    /// A network-audio device and the desk in its rings, run by the Node service (R.33).
    pub netaudio: NetAudioSetting,
    /// Routers, run by the Node service (§N.29).
    pub routers: RoutersSetting,
    /// The IDN Site Manager, run by the Node service (§N.12: this computer runs the site).
    pub sitemanager: SiteManagerSetting,
    /// The switcher and the mixer started at log-on (§N.14.4).
    pub apps: AppsSetting,
    /// The services switched off, kept with their settings (§N.14.4).
    pub services_off: ServicesOff,
    /// Services switched on or off for now from the panel (not kept: until the Node
    /// starts again, then each as `services_off` / its own switch says).
    pub services_now: ServicesNow,
    /// Keep the computer from sleeping while a service runs (on unless turned off).
    pub keep_awake: bool,
    /// The site clock (spec/extensions/idn-clock.md).
    pub clock: ClockSettings,
    /// Remembered sites (§N.43).
    pub sites: SitesSetting,
    /// This machine's sample rate when it isn't the site's (`node::rate`, §N.40): `None`,
    /// the site option `audio.rate`, else 48 kHz.
    pub audio_rate: Option<u32>,
    /// Ask before a program not seen before uses this machine's identity (§N.8.1).
    pub approve_programs: bool,
    /// Other computers may ask this one to show a PIN for a link (IDN Remote, §N.32).
    /// On unless turned off.
    pub link_requests: bool,
    /// Programs allowed or blocked (§N.8.1).
    pub programs: Vec<ProgramRule>,
    /// The PIN that leaves the panels' simple mode (§N.20), as an Argon2id hash; `None`:
    /// leaving takes just the button.
    pub panel_pin: Option<String>,
    /// The PIN is the Site Manager's: the panels (and this machine) can't change it.
    pub panel_site_only: bool,
    /// Locked by the site (N4, idn-site-manager.md §SM.3): settings, services and routes change only from
    /// the Site Manager.
    pub site_lock: bool,
}

impl std::fmt::Debug for Settings {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            name,
            name_set,
            server,
            site,
            interface,
            psk: _,
            require,
            panel_port,
            saved_ports,
            lan_password: _,
            auto_site,
            lan_port,
            video,
            audio,
            capture,
            sitelink,
            aes67,
            listen,
            data,
            omt,
            captions,
            netaudio,
            routers,
            sitemanager,
            apps,
            services_off,
            services_now,
            keep_awake,
            clock,
            sites,
            audio_rate,
            approve_programs,
            link_requests,
            programs,
            panel_pin: _,
            panel_site_only,
            site_lock,
        } = self;
        f.debug_struct("Settings")
            .field("name", name)
            .field("name_set", name_set)
            .field("server", server)
            .field("site", site)
            .field("interface", interface)
            .field("psk", &idn_common::secret::hidden(&self.psk))
            .field("require", require)
            .field("panel_port", panel_port)
            .field("saved_ports", saved_ports)
            .field(
                "lan_password",
                &idn_common::secret::hidden(&self.lan_password),
            )
            .field("auto_site", auto_site)
            .field("lan_port", lan_port)
            .field("video", video)
            .field("audio", audio)
            .field("capture", capture)
            .field("sitelink", sitelink)
            .field("aes67", aes67)
            .field("listen", listen)
            .field("data", data)
            .field("omt", omt)
            .field("captions", captions)
            .field("netaudio", netaudio)
            .field("routers", routers)
            .field("sitemanager", sitemanager)
            .field("apps", apps)
            .field("services_off", services_off)
            .field("services_now", services_now)
            .field("keep_awake", keep_awake)
            .field("clock", clock)
            .field("sites", sites)
            .field("audio_rate", audio_rate)
            .field("approve_programs", approve_programs)
            .field("link_requests", link_requests)
            .field("programs", programs)
            .field("panel_pin", &idn_common::secret::hidden(&self.panel_pin))
            .field("panel_site_only", panel_site_only)
            .field("site_lock", site_lock)
            .finish()
    }
}

/// A program allowed or blocked by the operator (§N.8.1), by its executable's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramRule {
    /// The executable's full path, as the operating system reports it.
    pub path: String,
    /// Allowed (else blocked).
    pub allow: bool,
    /// The name it gave when it was decided on.
    pub app: String,
}

/// Where a program stands with the Node (§N.8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// May use the machine's identity: approval is off, it is allowed, or it is one of
    /// the IDN programs installed with the Node.
    Allowed,
    /// Connected, but signs nothing until the operator allows it.
    Pending,
    /// Blocked by the operator: refused.
    Blocked,
}

impl Approval {
    pub(super) fn name(self) -> &'static str {
        match self {
            Approval::Allowed => "allowed",
            Approval::Pending => "pending",
            Approval::Blocked => "blocked",
        }
    }
}

/// The IDN programs installed with the Node (`idn…` in IDN's programs folder: its own
/// executable's, or the one a program hosting it set): allowed without asking. Not the
/// whole folder: on Linux that is /usr/bin.
pub(super) fn installed_with_node(exe: &str) -> bool {
    let p = Path::new(exe);
    let named_idn = p
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("idn"));
    let here = idn_common::paths::programs_dir();
    named_idn
        && here.is_some_and(|h| {
            p.parent()
                .is_some_and(|d| same_path(&d.to_string_lossy(), &h.to_string_lossy()))
        })
}

/// Two program paths the same: letter case aside on Windows (the same program started as
/// `C:\Program Files\…` and `c:\program files\…` didn't match its rule).
pub(crate) fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// Remembered sites' settings (§N.43).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SitesSetting {
    /// Switch to the one other remembered site found when the active one is out of reach.
    pub auto_switch: bool,
    /// How long the active site is out of reach before that (seconds).
    pub switch_after: u64,
    /// How many joined sites are remembered at most (1–64).
    pub max: u32,
}

impl Default for SitesSetting {
    fn default() -> Self {
        SitesSetting {
            auto_switch: true,
            switch_after: 120,
            max: 8,
        }
    }
}

impl SitesSetting {
    /// Sets `auto_switch`, `switch_after` (seconds, 10–86400) or `max` (1–64).
    pub fn set(&mut self, k: &str, v: &str) -> Result<(), String> {
        let v = v.trim();
        match k {
            "auto_switch" => {
                self.auto_switch = idn_common::text::parse_on_off(v)
                    .ok_or_else(|| format!("sites.auto_switch: on or off, not {v:?}"))?;
            }
            "switch_after" => {
                self.switch_after = v
                    .parse()
                    .ok()
                    .filter(|n| (10..=86_400).contains(n))
                    .ok_or_else(|| format!("sites.switch_after: 10 to 86400 seconds, not {v:?}"))?;
            }
            "max" => {
                self.max = v
                    .parse()
                    .ok()
                    .filter(|n| (1..=64).contains(n))
                    .ok_or_else(|| format!("sites.max: 1 to 64, not {v:?}"))?;
            }
            _ => return Err(format!("no setting sites.{k}")),
        }
        Ok(())
    }
}

/// The site clock's settings (idn-clock.md §C.2, §C.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockSettings {
    /// Run PTP (default on).
    pub on: bool,
    /// The PTP domain (the site option `clock.domain`, default 0).
    pub domain: u8,
    /// priority1, when set; else 200 on the machine hosting the site's server (its Site
    /// Manager), 248 elsewhere.
    pub priority1: Option<u8>,
    /// Automatic (default: v2, and a bridge by itself on the machine that should join the
    /// two while Dante-compatible equipment keeps time in v1, idn-clock.md §C.8), v2, v1
    /// (the clock of Dante-compatible equipment without AES67: follows its leader, or
    /// leads where none is), or both as a bridge (§C.7, roadmap R.31).
    pub protocol: idn_open_protocol::ptp::Protocol,
    /// The clocks this one may follow, by identity (`ClockConfig::leaders`); empty: any (or
    /// as the switch `IDN_CLOCK_LEADERS` says).
    pub leaders: Vec<[u8; 8]>,
    /// `clock.leader` as the settings file has it, where that can't be read: no clock is
    /// followed until it is set again.
    pub leaders_unread: Option<String>,
}

impl ClockSettings {
    /// The leaders as `clock.leader` is written, separated by commas (none: empty).
    pub fn leaders_text(&self) -> String {
        if let Some(raw) = &self.leaders_unread {
            return raw.clone();
        }
        self.leaders
            .iter()
            .map(idn_open_protocol::ptp::identity_str)
            .collect::<Vec<_>>()
            .join(",")
    }
}

impl Default for ClockSettings {
    fn default() -> Self {
        ClockSettings {
            on: true,
            domain: 0,
            priority1: None,
            protocol: idn_open_protocol::ptp::Protocol::Auto,
            leaders: Vec::new(),
            leaders_unread: None,
        }
    }
}

/// The LAN panel's port (§N.11.3).
pub const LAN_PANEL_PORT: u16 = idn_common::ports::NODE_LAN_API;

/// A change of settings: `None` leaves a setting as it is; for the optional ones,
/// `Some(None)` clears it.
#[derive(Clone, Default)]
pub struct Change {
    pub name: Option<String>,
    /// Ask before new programs use the machine's identity (§N.8.1).
    pub approve_programs: Option<bool>,
    /// Other computers may ask for a link (§N.32).
    pub link_requests: Option<bool>,
    /// A program rule: (`allow`, `block` or `forget`, the executable's path, its name).
    pub program: Option<(String, String, String)>,
    pub server: Option<Option<String>>,
    pub interface: Option<Option<String>>,
    /// The passphrase in clear (stretched before it is kept).
    pub passphrase: Option<Option<String>>,
    pub require: Option<bool>,
    /// The LAN panel's password in clear (hashed before it is kept).
    pub lan_password: Option<Option<String>>,
    /// The LAN panel's password already hashed (from the Site Manager).
    pub lan_password_hash: Option<Option<String>>,
    /// The simple-mode PIN in clear (hashed before it is kept; §N.20).
    pub panel_pin: Option<Option<String>>,
    /// The simple-mode PIN already hashed (from the Site Manager).
    pub panel_pin_hash: Option<Option<String>>,
    /// Only the Site Manager may change the PIN.
    pub panel_site_only: Option<bool>,
    /// The change comes from the Site Manager (it may change a PIN the site holds).
    pub from_site: bool,
    /// Lock or unlock the machine's settings to the site (N4, idn-site-manager.md §SM.3): the Site Manager's.
    pub site_lock: Option<bool>,
    /// The services switched off, the whole list (one id a line; §N.14.4): a copy or a
    /// template from the Site Manager (idn-site-manager.md §SM.5.1).
    pub services_off: Option<String>,
    pub auto_site: Option<bool>,
    /// Video settings to change, by name (`threads`, `parallel_decode`, `encoding`,
    /// `decoding`, `ndi`; an empty value unsets one): [`VideoSettings::set`].
    pub video: Vec<(String, String)>,
    /// Sound bridges to change, by name (`mic`, `mic_name`, `mic_device`, `apps`):
    /// [`AudioBridges::set`].
    pub audio: Vec<(String, String)>,
    /// Capture bridges to change (`screens`, `webcams`): [`CaptureBridges::set`].
    pub capture: Vec<(String, String)>,
    /// Site link settings to change (`mode`, `address`, `port`, `limit`, `groups`):
    /// [`SiteLinkSetting::set`].
    pub sitelink: Vec<(String, String)>,
    /// AES67 streams to change (`sends`, `recvs`): [`Aes67Bridges::set`].
    pub aes67: Vec<(String, String)>,
    /// Listening settings to change (`channels`, `port`, `title`, `kbps`):
    /// [`ListenSetting::set`].
    pub listen: Vec<(String, String)>,
    /// IDN Data settings to change (`on`, `port`): [`DataSetting::set`].
    pub data: Vec<(String, String)>,
    /// OMT bridges to change (`sends`, `recvs`): [`OmtBridges::set`].
    pub omt: Vec<(String, String)>,
    /// Captions settings to change: [`CaptionsSetting::set`].
    pub captions: Vec<(String, String)>,
    /// Network-audio settings to change: [`NetAudioSetting::set`].
    pub netaudio: Vec<(String, String)>,
    /// Routers settings to change (`list`, `route`): [`RoutersSetting::set`].
    pub routers: Vec<(String, String)>,
    /// Site Manager settings to change (`on`, `port`): [`SiteManagerSetting::set`].
    pub sitemanager: Vec<(String, String)>,
    /// Autostart settings to change (`switcher`, `mixer`): [`AppsSetting::set`].
    pub apps: Vec<(String, String)>,
    /// `sites.*` edits (§N.43).
    pub sites: Vec<(String, String)>,
    /// A service switched on or off by its id (§N.14.4): both now and whether it starts
    /// by itself (the command line's and the Site Manager's switch).
    pub service: Option<(String, bool)>,
    /// A service switched on or off for now only (the panel's switch).
    pub service_now: Option<(String, bool)>,
    /// Whether a service starts by itself (at start-up, or when someone logs on).
    pub service_auto: Option<(String, bool)>,
    /// Keep the computer awake while services run.
    pub keep_awake: Option<bool>,
    /// The site clock on or off.
    pub clock: Option<bool>,
    pub clock_domain: Option<u8>,
    /// PTP automatic, v2, v1 or both (a bridge).
    pub clock_protocol: Option<idn_open_protocol::ptp::Protocol>,
    /// priority1; `Some(None)`: automatic.
    pub clock_priority: Option<Option<u8>>,
    /// The clocks it may follow; none in it: any.
    pub clock_leader: Option<Vec<[u8; 8]>>,
    /// The machine's own sample rate; `Some(None)`: the site's again.
    pub audio_rate: Option<Option<u32>>,
}

impl std::fmt::Debug for Change {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            name,
            approve_programs,
            link_requests,
            program,
            server,
            interface,
            passphrase: _,
            require,
            lan_password: _,
            lan_password_hash: _,
            panel_pin: _,
            panel_pin_hash: _,
            panel_site_only,
            from_site,
            site_lock,
            services_off,
            auto_site,
            video,
            audio,
            capture,
            sitelink,
            aes67,
            listen,
            data,
            omt,
            captions,
            netaudio,
            routers,
            sitemanager,
            apps,
            sites,
            service,
            service_now,
            service_auto,
            keep_awake,
            clock,
            clock_domain,
            clock_protocol,
            clock_priority,
            clock_leader,
            audio_rate,
        } = self;
        f.debug_struct("Change")
            .field("name", name)
            .field("approve_programs", approve_programs)
            .field("link_requests", link_requests)
            .field("program", program)
            .field("server", server)
            .field("interface", interface)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(idn_common::secret::hidden),
            )
            .field("require", require)
            .field(
                "lan_password",
                &self.lan_password.as_ref().map(idn_common::secret::hidden),
            )
            .field(
                "lan_password_hash",
                &self
                    .lan_password_hash
                    .as_ref()
                    .map(idn_common::secret::hidden),
            )
            .field(
                "panel_pin",
                &self.panel_pin.as_ref().map(idn_common::secret::hidden),
            )
            .field(
                "panel_pin_hash",
                &self.panel_pin_hash.as_ref().map(idn_common::secret::hidden),
            )
            .field("panel_site_only", panel_site_only)
            .field("from_site", from_site)
            .field("site_lock", site_lock)
            .field("services_off", services_off)
            .field("auto_site", auto_site)
            .field("video", video)
            .field("audio", audio)
            .field("capture", capture)
            .field("sitelink", sitelink)
            .field("aes67", aes67)
            .field("listen", listen)
            .field("data", data)
            .field("omt", omt)
            .field("captions", captions)
            .field("netaudio", netaudio)
            .field("routers", routers)
            .field("sitemanager", sitemanager)
            .field("apps", apps)
            .field("sites", sites)
            .field("service", service)
            .field("service_now", service_now)
            .field("service_auto", service_auto)
            .field("keep_awake", keep_awake)
            .field("clock", clock)
            .field("clock_domain", clock_domain)
            .field("clock_protocol", clock_protocol)
            .field("clock_priority", clock_priority)
            .field("clock_leader", clock_leader)
            .field("audio_rate", audio_rate)
            .finish()
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn a_debug_line_has_no_secret() {
        let change = Change {
            passphrase: Some(Some("hunter2".into())),
            lan_password: Some(Some("hunter2".into())),
            lan_password_hash: Some(Some("hunter2".into())),
            panel_pin: Some(Some("hunter2".into())),
            panel_pin_hash: Some(Some("hunter2".into())),
            ..Default::default()
        };
        let line = format!("{:?}", change);
        assert!(!line.contains("hunter2"), "{line}");
    }
}
