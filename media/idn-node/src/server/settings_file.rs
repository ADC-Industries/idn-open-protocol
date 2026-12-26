//! The Node's settings: their defaults, and the document they are kept in (`node.toml`,
//! idn-node.md §N.45). The Node owns the keys of [`NODE_KEYS`] in it; the rest of the
//! document is the modules' (`[health]`, `[mqtt]`, `[outbox]`, …) or a key the Node
//! doesn't know, kept as it was whenever the Node saves its part.

use super::*;
use idn_common::fsutil::{Saved, read_saved};

/// The settings document in the state folder: the Node's settings and the modules'.
pub const SETTINGS_FILE: &str = "node.toml";

/// The machine's own values of the Node's keys, without any site's pushed values
/// (§N.43.1), beside the settings document.
pub const OWN_SETTINGS_FILE: &str = "own.toml";

/// The Node's keys in the settings document: its settings of §N.13–§N.43. `name` is the
/// machine's, there only when it was set on purpose (§N.45).
pub const NODE_KEYS: [&str; 34] = [
    "name",
    "server",
    "site",
    "interface",
    "psk",
    "require",
    "panel_port",
    "lan_port",
    "lan_password",
    "auto_site",
    "keep_awake",
    "audio_rate",
    "approve_programs",
    "link_requests",
    "panel_pin",
    "panel_site_only",
    "site_lock",
    "services_off",
    "programs",
    "clock",
    "sites",
    "video",
    "audio",
    "capture",
    "sitelink",
    "aes67",
    "listen",
    "data",
    "omt",
    "captions",
    "netaudio",
    "routers",
    "sitemanager",
    "apps",
];

/// Whether `k` is one of the Node's keys in the settings document.
pub fn is_node_key(k: &str) -> bool {
    NODE_KEYS.contains(&k)
}

/// The Node's keys never shown on the local API nor put in a backup: the site's
/// passphrase key and the hashes of the LAN password and the simple-mode PIN.
pub const NODE_SECRET_KEYS: [&str; 3] = ["psk", "lan_password", "panel_pin"];

/// The Node's keys a settings document can't change (§N.45): the active site, its
/// passphrase key and its lock and PIN hold (the sites' and the Site Manager's), and the
/// panels' ports (the command line's, or the file's while the Node is stopped). Given
/// with the value they have, they are taken as "unchanged".
pub const NODE_FIXED_KEYS: [&str; 6] = [
    "site",
    "psk",
    "panel_port",
    "lan_port",
    "site_lock",
    "panel_site_only",
];

/// Held through every read-modify-write of the settings document in this process: the
/// Node saving its part, and the local API writing the modules' part.
pub static DOCUMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The settings document at `path` as a table: none, or one that can't be read, empty
/// (read as it is, never set aside: the Node's own load does that).
pub fn read_document(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default()
}

/// The settings document's bytes as a table, `None` for one that isn't TOML.
fn parse_document(b: &[u8]) -> Option<toml::Table> {
    toml::from_str(std::str::from_utf8(b).ok()?).ok()
}

/// One of the Node's settings tables (`[video]`, `[audio]`, …), read and written by name
/// as the panels, `idn-node set` and the Site Manager give them.
pub(super) trait SettingTable: Clone + PartialEq + Default {
    fn element(&self) -> Element;
    fn put(&mut self, k: &str, v: &str) -> Result<(), String>;
}

macro_rules! setting_tables {
    ($($t:ty),*) => {$(
        impl SettingTable for $t {
            fn element(&self) -> Element {
                self.to_element()
            }
            fn put(&mut self, k: &str, v: &str) -> Result<(), String> {
                self.set(k, v)
            }
        }
    )*};
}

setting_tables!(
    VideoSettings,
    AudioBridges,
    CaptureBridges,
    SiteLinkSetting,
    Aes67Bridges,
    ListenSetting,
    DataSetting,
    OmtBridges,
    CaptionsSetting,
    NetAudioSetting,
    RoutersSetting,
    SiteManagerSetting,
    AppsSetting
);

/// A setting's text as a TOML value: `true` and `false` as booleans, a whole number
/// written as one as an integer, anything else as a string (read back as the same text).
fn typed(s: &str) -> toml::Value {
    match s {
        "true" => toml::Value::Boolean(true),
        "false" => toml::Value::Boolean(false),
        _ => match s.parse::<i64>() {
            Ok(i) if i.to_string() == s => toml::Value::Integer(i),
            _ => toml::Value::String(s.to_owned()),
        },
    }
}

/// A TOML value as the text a setting takes; `None` for a list or a table.
pub(super) fn text_of(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A settings table into document `out` as `name`: its keys that differ from its
/// defaults, typed; none, left out.
fn table_out<T: SettingTable>(out: &mut toml::Table, name: &str, keys: &[&str], v: &T) {
    let (e, d) = (v.element(), T::default().element());
    let t: toml::Table = keys
        .iter()
        .filter_map(|k| {
            let a = e.attr(k)?;
            (Some(a) != d.attr(k)).then(|| ((*k).to_owned(), typed(a)))
        })
        .collect();
    if !t.is_empty() {
        out.insert(name.to_owned(), toml::Value::Table(t));
    }
}

/// A settings table read from the document onto `v`: each key given set; `strict`, an
/// unknown key or a bad value is an error (else left out).
fn table_in<T: SettingTable>(
    v: &mut T,
    name: &str,
    keys: &[&str],
    given: &toml::Value,
    strict: bool,
) -> Result<(), String> {
    let Some(t) = given.as_table() else {
        return fail(strict, format!("{name}: a table"));
    };
    for (k, x) in t {
        if !keys.contains(&k.as_str()) {
            fail(strict, format!("no setting {name}.{k}"))?;
            continue;
        }
        let Some(text) = text_of(x) else {
            fail(strict, format!("{name}.{k}: a value, not a list or table"))?;
            continue;
        };
        if let Err(e) = v.put(k, &text) {
            fail(strict, format!("{name}.{k}: {e}"))?;
        }
    }
    Ok(())
}

/// A key's changes between two values of a settings table, as edits (`(key, text)`; an
/// empty text unsets).
pub(super) fn table_edits<T: SettingTable>(
    now: &T,
    want: &T,
    keys: &[&str],
) -> Vec<(String, String)> {
    let (a, b) = (now.element(), want.element());
    keys.iter()
        .filter(|k| a.attr(k) != b.attr(k))
        .map(|k| ((*k).to_owned(), b.attr(k).unwrap_or("").to_owned()))
        .collect()
}

/// `strict`: the error; else nothing (the value left out, the default kept).
fn fail(strict: bool, e: String) -> Result<(), String> {
    if strict { Err(e) } else { Ok(()) }
}

fn as_bool(v: &toml::Value) -> Option<bool> {
    match v {
        toml::Value::Boolean(b) => Some(*b),
        toml::Value::String(s) => idn_common::text::parse_on_off(s),
        _ => None,
    }
}

fn as_int(v: &toml::Value) -> Option<i64> {
    match v {
        toml::Value::Integer(i) => Some(*i),
        toml::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A text setting: `None` when empty.
fn as_opt_text(v: &toml::Value) -> Option<Option<String>> {
    let t = text_of(v)?;
    let t = t.trim();
    Some((!t.is_empty()).then(|| t.to_owned()))
}

impl Settings {
    /// Every service these settings ask for, the switched-off ones too (§N.14.4).
    pub fn services(&self) -> Vec<idn_node_support::bridges::Service> {
        idn_node_support::bridges::services(
            &idn_open_protocol::discovery::hostname(),
            super::MACHINE_RATE.load(std::sync::atomic::Ordering::Relaxed),
            &self.audio,
            &self.capture,
            &self.sitelink,
            &self.aes67,
            &self.listen,
            &self.data,
            &self.omt,
            &self.captions,
            &self.sitemanager,
            &self.apps,
            &self.netaudio,
            &self.services_off,
            &self.services_now,
        )
    }

    pub(super) fn defaults() -> Self {
        Settings {
            name: idn_open_protocol::discovery::hostname().to_uppercase(),
            name_set: false,
            server: None,
            site: None,
            interface: None,
            psk: None,
            require: false,
            panel_port: PANEL_PORT,
            saved_ports: None,
            lan_password: None,
            auto_site: true,
            lan_port: LAN_PANEL_PORT,
            video: VideoSettings::default(),
            audio: AudioBridges::default(),
            capture: CaptureBridges::default(),
            sitelink: SiteLinkSetting::default(),
            aes67: Aes67Bridges::default(),
            listen: ListenSetting::default(),
            data: DataSetting::default(),
            omt: OmtBridges::default(),
            captions: CaptionsSetting::default(),
            netaudio: NetAudioSetting::default(),
            routers: RoutersSetting::default(),
            sitemanager: SiteManagerSetting::default(),
            apps: AppsSetting::default(),
            services_off: ServicesOff::default(),
            services_now: ServicesNow::default(),
            keep_awake: true,
            audio_rate: None,
            clock: ClockSettings::default(),
            sites: SitesSetting::default(),
            approve_programs: false,
            link_requests: true,
            panel_pin: None,
            panel_site_only: false,
            site_lock: false,
            programs: Vec::new(),
        }
    }

    /// [`Self::load_told`], the settings alone.
    #[cfg(test)]
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        Ok(Settings::load_told(path)?.0)
    }

    /// The Node's part of the settings document at `path` ([`Self::read`]), the defaults when
    /// there is none; and what was wrong with one that was damaged and set aside.
    pub(super) fn load_told(path: &Path) -> io::Result<(Self, Option<String>)> {
        let (s, damaged) = Settings::read_told(path)?;
        Ok((s.unwrap_or_else(Settings::defaults), damaged))
    }

    /// The Node's part of the settings document at `path` (its other keys aren't the
    /// Node's); `None` when there is none. A document that isn't TOML is set aside
    /// (`node.toml.bad-…`) and said, and there is none then. One that is there and can't be
    /// read now is an error ([`Code::Busy`]) and stays where it is: never taken for none.
    pub(super) fn read(path: &Path) -> io::Result<Option<Self>> {
        Ok(Settings::read_told(path)?.0)
    }

    /// [`Self::read`], and what was wrong with a document that was damaged and set aside.
    fn read_told(path: &Path) -> io::Result<(Option<Self>, Option<String>)> {
        let t = match read_saved(path, parse_document) {
            Saved::Read(Some(t)) => t,
            Saved::Read(None) => return Ok((None, None)),
            Saved::Damaged(why) => {
                idn_common::log::log_or_stderr(&format!("idn-node: settings: {why}"));
                return Ok((None, Some(why)));
            }
            Saved::Unread(why) => return Err(Code::Busy.io(why)),
        };
        let mut s = Settings::read_over(Settings::defaults(), &t, false)
            .unwrap_or_else(|_| Settings::defaults());
        // Only services there are switched off (as each change keeps it): an id of none
        // is dropped.
        let ids: std::collections::BTreeSet<String> =
            s.services().into_iter().map(|x| x.id).collect();
        s.services_off.0.retain(|id| ids.contains(id));
        Ok((Some(s), None))
    }

    /// The settings that say who may do something and can't be read as the file has them,
    /// each with why: they allow nobody until they are set again.
    pub(super) fn not_taken(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(raw) = &self.clock.leaders_unread {
            let why = idn_open_protocol::ptp::parse_leaders(raw).err();
            out.push(("clock.leader", why.unwrap_or_default()));
        }
        let n = &self.netaudio;
        for (key, name, raw) in [
            ("locked", "netaudio.locked", &n.locked_unread),
            ("controllers", "netaudio.controllers", &n.controllers_unread),
        ] {
            if let Some(raw) = raw {
                let why = NetAudioSetting::default().set(key, raw).err();
                out.push((name, why.unwrap_or_default()));
            }
        }
        out
    }

    /// The settings of a start that couldn't read its own: the defaults, but nothing joined,
    /// switched to or linked with. (With the plain defaults the machine passed for a new one
    /// in no site, and asked the first site it found to join.)
    pub(super) fn while_unread() -> Self {
        let mut s = Settings::defaults();
        s.auto_site = false;
        s.sites.auto_switch = false;
        s.link_requests = false;
        s
    }

    /// The Node's part of the settings document at `path` as it is now, read only (never
    /// set aside): for a reader beside the Node (the link's MQTT endpoint).
    pub fn peek(path: &Path) -> Settings {
        Settings::read_over(Settings::defaults(), &read_document(path), false)
            .unwrap_or_else(|_| Settings::defaults())
    }

    /// Checks the Node's keys of a settings document as the Node reads them: a bad value,
    /// or an unknown key in one of its tables, is an error. The LAN password and the PIN
    /// may be given in clear (hashed when taken).
    pub fn check_document(t: &toml::Table) -> Result<(), String> {
        Settings::read_over(Settings::defaults(), t, true).map(|_| ())
    }

    /// The Node's keys of document `t` read over `base`: each key given set, the others as
    /// in `base`; keys not the Node's are left alone. `strict`: a bad value is an error
    /// (else left out, `base`'s kept).
    pub(super) fn read_over(base: Settings, t: &toml::Table, strict: bool) -> Result<Self, String> {
        use idn_node_support::bridges as br;
        let mut s = base;
        for (k, v) in t {
            match k.as_str() {
                "name" => match as_opt_text(v) {
                    Some(Some(n)) => {
                        // (Written only when set on purpose: one there was, the
                        // computer's own name too.)
                        s.name = n;
                        s.name_set = true;
                    }
                    _ => fail(strict, "name: a text, not empty".into())?,
                },
                "server" => match as_opt_text(v) {
                    Some(x) => s.server = x,
                    None => fail(strict, "server: a text".into())?,
                },
                "interface" => match as_opt_text(v) {
                    Some(Some(a)) if a.parse::<std::net::Ipv4Addr>().is_err() && strict => fail(
                        strict,
                        format!("interface {a:?}: an IPv4 address of this machine"),
                    )?,
                    Some(x) => s.interface = x,
                    None => fail(strict, "interface: a text".into())?,
                },
                "site" => match as_opt_text(v) {
                    Some(Some(slot)) if super::sites::valid_slot(&slot) => s.site = Some(slot),
                    Some(None) => s.site = None,
                    _ => fail(strict, "site: a slot's name (site-N)".into())?,
                },
                "psk" => match as_opt_text(v) {
                    Some(None) => s.psk = None,
                    Some(Some(text)) => {
                        match unb64(&text).and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()) {
                            Some(key) => s.psk = Some(key),
                            None => fail(strict, "psk: 32 bytes in base64".into())?,
                        }
                    }
                    None => fail(strict, "psk: a text".into())?,
                },
                "lan_password" | "panel_pin" => {
                    // Kept as an Argon2id hash; in clear only on the way in (strict).
                    let x = match as_opt_text(v) {
                        Some(Some(h)) if strict || h.starts_with("$argon2") => Some(h),
                        Some(_) => None,
                        None => {
                            fail(strict, format!("{k}: a text"))?;
                            continue;
                        }
                    };
                    if k == "lan_password" {
                        s.lan_password = x;
                    } else {
                        s.panel_pin = x;
                    }
                }
                "require" | "auto_site" | "keep_awake" | "approve_programs" | "link_requests"
                | "panel_site_only" | "site_lock" => {
                    let Some(b) = as_bool(v) else {
                        fail(strict, format!("{k}: true or false"))?;
                        continue;
                    };
                    let field = match k.as_str() {
                        "require" => &mut s.require,
                        "auto_site" => &mut s.auto_site,
                        "keep_awake" => &mut s.keep_awake,
                        "approve_programs" => &mut s.approve_programs,
                        "link_requests" => &mut s.link_requests,
                        "panel_site_only" => &mut s.panel_site_only,
                        _ => &mut s.site_lock,
                    };
                    *field = b;
                }
                "panel_port" | "lan_port" => {
                    match as_int(v)
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|p| *p > 0)
                    {
                        Some(p) if k == "panel_port" => s.panel_port = p,
                        Some(p) => s.lan_port = p,
                        None => fail(strict, format!("{k}: a port, 1 to 65535"))?,
                    }
                }
                "audio_rate" => match text_of(v) {
                    Some(t) if t.trim().is_empty() => s.audio_rate = None,
                    Some(t) => match idn_open_protocol::node::rate::parse(&t) {
                        Some(r) => s.audio_rate = Some(r),
                        None => fail(strict, "audio_rate: 44100, 48000 or 96000".into())?,
                    },
                    None => fail(strict, "audio_rate: 44100, 48000 or 96000".into())?,
                },
                "services_off" => match v {
                    toml::Value::Array(a) if a.iter().all(|x| x.is_str()) => {
                        s.services_off = ServicesOff(
                            a.iter()
                                .filter_map(|x| x.as_str())
                                .map(str::trim)
                                .filter(|x| !x.is_empty())
                                .map(str::to_owned)
                                .collect(),
                        );
                    }
                    toml::Value::String(t) => s.services_off = ServicesOff::parse(t),
                    _ => fail(strict, "services_off: a list of service ids".into())?,
                },
                "programs" => {
                    let Some(a) = v.as_array() else {
                        fail(strict, "programs: a list of {path, allow, app}".into())?;
                        continue;
                    };
                    let mut rules = Vec::new();
                    for r in a {
                        let path = r.get("path").and_then(|p| p.as_str()).unwrap_or("");
                        let app = r.get("app").and_then(|p| p.as_str()).unwrap_or("");
                        let allow = r.get("allow").and_then(as_bool);
                        match allow {
                            Some(allow)
                                if !path.is_empty()
                                    && !path.chars().chain(app.chars()).any(char::is_control) =>
                            {
                                rules.retain(|x: &ProgramRule| x.path != path);
                                rules.push(ProgramRule {
                                    path: path.to_owned(),
                                    allow,
                                    app: app.to_owned(),
                                });
                            }
                            _ => fail(
                                strict,
                                "programs: each {path, allow = true|false, app}, no control characters"
                                    .into(),
                            )?,
                        }
                    }
                    s.programs = rules;
                }
                "clock" => {
                    let Some(t) = v.as_table() else {
                        fail(strict, "clock: a table".into())?;
                        continue;
                    };
                    for (ck, cv) in t {
                        match ck.as_str() {
                            "on" => match as_bool(cv) {
                                Some(b) => s.clock.on = b,
                                None => fail(strict, "clock.on: true or false".into())?,
                            },
                            "domain" => match as_int(cv).and_then(|d| u8::try_from(d).ok()) {
                                Some(d) => s.clock.domain = d,
                                None => fail(strict, "clock.domain: 0 to 255".into())?,
                            },
                            "priority" => match text_of(cv) {
                                Some(p) if p.trim().is_empty() => s.clock.priority1 = None,
                                Some(p) => match p.trim().parse::<u8>() {
                                    Ok(p) => s.clock.priority1 = Some(p),
                                    Err(_) => fail(
                                        strict,
                                        "clock.priority: 0 to 255, or empty: automatic".into(),
                                    )?,
                                },
                                None => fail(strict, "clock.priority: 0 to 255".into())?,
                            },
                            // (One that can't be read lets no clock lead, rather than
                            // any.)
                            "leader" => {
                                let raw = text_of(cv).unwrap_or_else(|| cv.to_string());
                                match idn_open_protocol::ptp::parse_leaders(&raw) {
                                    Ok(l) => {
                                        s.clock.leaders = l;
                                        s.clock.leaders_unread = None;
                                    }
                                    Err(e) => {
                                        fail(strict, format!("clock.leader: {e}"))?;
                                        s.clock.leaders.clear();
                                        s.clock.leaders_unread = Some(raw);
                                    }
                                }
                            }
                            "protocol" => match cv
                                .as_str()
                                .and_then(idn_open_protocol::ptp::Protocol::parse)
                            {
                                Some(p) => s.clock.protocol = p,
                                None => {
                                    fail(strict, "clock.protocol: auto, v2, v1 or both".into())?
                                }
                            },
                            other => fail(strict, format!("no setting clock.{other}"))?,
                        }
                    }
                }
                "sites" => {
                    let Some(t) = v.as_table() else {
                        fail(strict, "sites: a table".into())?;
                        continue;
                    };
                    for (sk, sv) in t {
                        match text_of(sv) {
                            Some(x) => {
                                if let Err(e) = s.sites.set(sk, &x) {
                                    fail(strict, e)?;
                                }
                            }
                            None => fail(strict, format!("sites.{sk}: a value"))?,
                        }
                    }
                }
                "video" => table_in(
                    &mut s.video,
                    k,
                    &idn_open_protocol::node::video::KEYS,
                    v,
                    strict,
                )?,
                "audio" => table_in(&mut s.audio, k, &br::AUDIO_KEYS, v, strict)?,
                "capture" => table_in(&mut s.capture, k, &br::CAPTURE_KEYS, v, strict)?,
                "sitelink" => table_in(&mut s.sitelink, k, &br::SITELINK_KEYS, v, strict)?,
                "aes67" => table_in(&mut s.aes67, k, &br::AES67_KEYS, v, strict)?,
                "listen" => table_in(&mut s.listen, k, &br::LISTEN_KEYS, v, strict)?,
                "data" => table_in(&mut s.data, k, &br::DATA_KEYS, v, strict)?,
                "omt" => table_in(&mut s.omt, k, &br::OMT_KEYS, v, strict)?,
                "captions" => table_in(&mut s.captions, k, &br::CAPTIONS_KEYS, v, strict)?,
                "netaudio" => {
                    table_in(&mut s.netaudio, k, &br::NETAUDIO_KEYS, v, strict)?;
                    // (Who may change it, where that can't be read: nobody, rather than
                    // anyone.)
                    for key in NetAudioSetting::KEPT {
                        if let Some(x) = v.get(key) {
                            let raw = text_of(x).unwrap_or_else(|| x.to_string());
                            s.netaudio.read_kept(key, &raw);
                        }
                    }
                }
                "routers" => table_in(&mut s.routers, k, &br::ROUTERS_KEYS, v, strict)?,
                "sitemanager" => {
                    table_in(&mut s.sitemanager, k, &br::SITE_MANAGER_KEYS, v, strict)?
                }
                "apps" => table_in(&mut s.apps, k, &br::APPS_KEYS, v, strict)?,
                // Not the Node's: the modules' settings, or a key kept as it was.
                _ => {}
            }
        }
        Ok(s)
    }

    /// The Node's part of the settings document: its keys of [`NODE_KEYS`] (a table's
    /// keys only where they differ from its defaults; optional settings only when set, the
    /// name only when set on purpose).
    pub fn to_document(&self) -> toml::Table {
        let mut t = toml::Table::new();
        let text = |v: &str| toml::Value::String(v.to_owned());
        let b = toml::Value::Boolean;
        let int = |v: i64| toml::Value::Integer(v);
        // (The default left out: written, it was taken for a name set on purpose once the
        // computer had another.)
        if self.name_set {
            t.insert("name".into(), text(self.name.as_str()));
        }
        for (k, v) in [
            ("server", &self.server),
            ("site", &self.site),
            ("interface", &self.interface),
            ("lan_password", &self.lan_password),
            ("panel_pin", &self.panel_pin),
        ] {
            if let Some(v) = v {
                t.insert(k.into(), text(v.as_str()));
            }
        }
        if let Some(k) = self.psk {
            t.insert("psk".into(), text(b64(&k).as_str()));
        }
        // (The ports as saved, while a command line's are in effect for this run.)
        let (panel_port, lan_port) = self.saved_ports.unwrap_or((self.panel_port, self.lan_port));
        t.insert("panel_port".into(), int(panel_port.into()));
        t.insert("lan_port".into(), int(lan_port.into()));
        for (k, v) in [
            ("require", self.require),
            ("auto_site", self.auto_site),
            ("keep_awake", self.keep_awake),
            ("approve_programs", self.approve_programs),
            ("link_requests", self.link_requests),
            ("panel_site_only", self.panel_site_only),
            ("site_lock", self.site_lock),
        ] {
            t.insert(k.into(), b(v));
        }
        if let Some(r) = self.audio_rate {
            t.insert("audio_rate".into(), int(r.into()));
        }
        if !self.services_off.0.is_empty() {
            t.insert(
                "services_off".into(),
                toml::Value::Array(
                    self.services_off
                        .0
                        .iter()
                        .map(|x| text(x.as_str()))
                        .collect(),
                ),
            );
        }
        if !self.programs.is_empty() {
            let rules = self
                .programs
                .iter()
                .map(|r| {
                    let mut x = toml::Table::new();
                    x.insert("path".into(), text(r.path.as_str()));
                    x.insert("allow".into(), b(r.allow));
                    if !r.app.is_empty() {
                        x.insert("app".into(), text(r.app.as_str()));
                    }
                    toml::Value::Table(x)
                })
                .collect();
            t.insert("programs".into(), toml::Value::Array(rules));
        }
        let mut clock = toml::Table::new();
        clock.insert("on".into(), b(self.clock.on));
        clock.insert("domain".into(), int(self.clock.domain.into()));
        clock.insert("protocol".into(), text(self.clock.protocol.name()));
        if let Some(p) = self.clock.priority1 {
            clock.insert("priority".into(), int(p.into()));
        }
        let leaders = self.clock.leaders_text();
        if !leaders.is_empty() {
            clock.insert("leader".into(), text(leaders.as_str()));
        }
        t.insert("clock".into(), toml::Value::Table(clock));
        let mut sites = toml::Table::new();
        sites.insert("auto_switch".into(), b(self.sites.auto_switch));
        sites.insert(
            "switch_after".into(),
            int(i64::try_from(self.sites.switch_after).unwrap_or(i64::MAX)),
        );
        sites.insert("max".into(), int(self.sites.max.into()));
        t.insert("sites".into(), toml::Value::Table(sites));
        use idn_node_support::bridges as br;
        table_out(
            &mut t,
            "video",
            &idn_open_protocol::node::video::KEYS,
            &self.video,
        );
        table_out(&mut t, "audio", &br::AUDIO_KEYS, &self.audio);
        table_out(&mut t, "capture", &br::CAPTURE_KEYS, &self.capture);
        table_out(&mut t, "sitelink", &br::SITELINK_KEYS, &self.sitelink);
        table_out(&mut t, "aes67", &br::AES67_KEYS, &self.aes67);
        table_out(&mut t, "listen", &br::LISTEN_KEYS, &self.listen);
        table_out(&mut t, "data", &br::DATA_KEYS, &self.data);
        table_out(&mut t, "omt", &br::OMT_KEYS, &self.omt);
        table_out(&mut t, "captions", &br::CAPTIONS_KEYS, &self.captions);
        table_out(&mut t, "netaudio", &br::NETAUDIO_KEYS, &self.netaudio);
        table_out(&mut t, "routers", &br::ROUTERS_KEYS, &self.routers);
        table_out(
            &mut t,
            "sitemanager",
            &br::SITE_MANAGER_KEYS,
            &self.sitemanager,
        );
        table_out(&mut t, "apps", &br::APPS_KEYS, &self.apps);
        t
    }

    /// Saves the Node's part in the settings document at `path` (readable by the
    /// service only: it holds the passphrase key), the document's other keys kept as
    /// they are. A document there that isn't TOML is set aside first; one that can't be
    /// read is an error, nothing written (the other keys would be gone).
    pub(super) fn save(&self, path: &Path) -> io::Result<()> {
        let _one_at_a_time = DOCUMENT.lock_ok();
        let mut t = match read_saved(path, parse_document) {
            Saved::Read(t) => t.unwrap_or_default(),
            Saved::Unread(why) => {
                return Err(idn_common::err::other(format!("settings not saved: {why}")));
            }
            Saved::Damaged(why) => {
                idn_common::log::log_or_stderr(&format!("idn-node: settings: {why}"));
                toml::Table::new()
            }
        };
        t.retain(|k, _| !is_node_key(k));
        t.extend(self.to_document());
        let text = toml::to_string(&t).map_err(idn_common::err::invalid_input)?;
        write_private(path, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document that can't be read (a folder where it is) isn't written over: the save
    /// fails, and works again once it can be read, the modules' keys kept.
    #[test]
    fn settings_are_not_saved_over_a_document_that_cant_be_read() {
        let dir = idn_common::testing::TempDir::new("idn-node-unread-settings");
        let p = dir.join(SETTINGS_FILE);
        std::fs::create_dir(&p).unwrap();
        assert!(Settings::defaults().save(&p).is_err());
        assert!(p.is_dir(), "left where it is");
        assert!(idn_common::fsutil::set_aside_copies(&p).is_empty());
        std::fs::remove_dir(&p).unwrap();
        std::fs::write(&p, "[health]\nevery = 5\n").unwrap();
        Settings::defaults().save(&p).unwrap();
        assert!(read_document(&p).contains_key("health"));
    }
}
