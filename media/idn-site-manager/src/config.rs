//! The Site Manager's configuration in one place (spec/extensions/idn-site-manager.md
//! §SM.2.6): each setting from the first layer that has it, highest first:
//!
//! 1. the command line (`--http-port`, `--quic-port`);
//! 2. the environment (`IDN_HTTP`, `IDN_QUIC`, …);
//! 3. `<folder>/settings.env` (`KEY=value` lines, `#` comments: the settings of a service
//!    that has no environment of its own; the Windows installer writes it);
//! 4. what the API saved (`mqtt.json`, and the link's settings in the site's store:
//!    [`Layer::Api`]);
//! 5. the defaults.
//!
//! One exception, by design: **remote access** saved through the API (`PUT
//! /api/remote-access`: the forwarded address, STUN, port mapping, DDNS, the tunnel, site
//! media) wins over layers 1-3 once saved: a host's page changes it at run time, and the
//! start settings (`IDN_QUIC_PUBLIC`, `IDN_STUN`, `IDN_PORTMAP`, `IDN_DDNS…`,
//! `IDN_TUNNEL…`) are only its first value. Every start setting is read and checked once,
//! at the start (a bad value stops the start): the link's by
//! [`crate::link::server::Config::link_from_env`], the rest here ([`SmConfig::load`]);
//! both start paths (the console, the Windows service) build the Site Manager's settings
//! with [`SmConfig::host_config`].
//!
//! `settings.env` is read into the environment once, at the program's start
//! ([`load_settings_file`]), where a variable isn't set already: the settings read from
//! the environment elsewhere follow the same order, and [`layer`] tells which layer a
//! setting came from.

use crate::link::{address, on_off, on_off_given, public_urls, setting};
use idn_common::switches;
use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The settings file in the Site Manager's folder.
pub const SETTINGS_FILE: &str = "settings.env";
/// The link component's HTTP address when nothing sets `IDN_HTTP`.
pub const DEFAULT_HTTP: &str = "0.0.0.0:8080";
/// The QUIC links' UDP address when nothing sets `IDN_QUIC`.
pub const DEFAULT_QUIC: &str = "[::]:29206";

/// Where a setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// The command line.
    CommandLine,
    /// The environment.
    Environment,
    /// `<folder>/settings.env`.
    SettingsFile,
    /// A file the API writes (`mqtt.json`).
    Api,
    /// Nothing set it: the default.
    Default,
}

impl Layer {
    /// As the start line says it.
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::CommandLine => "command line",
            Layer::Environment => "environment",
            Layer::SettingsFile => SETTINGS_FILE,
            Layer::Api => "the API's",
            Layer::Default => "default",
        }
    }
}

/// A setting's value and the layer it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting<T> {
    /// The value.
    pub value: T,
    /// Where it came from.
    pub from: Layer,
}

/// The variables `settings.env` set (none were set before).
static FROM_FILE: OnceLock<BTreeSet<String>> = OnceLock::new();

/// Reads `<dir>/settings.env` into the environment: each `IDN_…` variable (but `IDN_DATA`,
/// which names the folder) that isn't set already. Once per process; a later call does
/// nothing.
///
/// # Safety
///
/// It sets environment variables: call it at the program's start, before any other
/// thread runs.
pub unsafe fn load_settings_file(dir: &Path) {
    if FROM_FILE.get().is_some() {
        return;
    }
    let mut set = BTreeSet::new();
    if let Ok(text) = std::fs::read_to_string(dir.join(SETTINGS_FILE)) {
        for (k, v) in parse_settings(&text) {
            if std::env::var_os(&k).is_none() {
                // SAFETY: the caller's: no other thread runs yet.
                unsafe { std::env::set_var(&k, &v) };
                set.insert(k);
            }
        }
    }
    let _ = FROM_FILE.set(set);
}

/// The `IDN_…` settings of a `settings.env` text, in order (`IDN_DATA` left out).
fn parse_settings(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .filter(|(k, _)| k.starts_with("IDN_") && *k != "IDN_DATA")
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// The layer environment setting `k` comes from: the environment, `settings.env`, or
/// (unset or empty) the default.
pub fn layer(k: &str) -> Layer {
    if switches::value(k).is_none_or(|v| v.trim().is_empty()) {
        Layer::Default
    } else if FROM_FILE.get().is_some_and(|s| s.contains(k)) {
        Layer::SettingsFile
    } else {
        Layer::Environment
    }
}

/// [`layer`] of a setting that is on or off ([`on_off`]): the default where its word is
/// neither, as the default is used then.
pub fn on_off_layer(k: &str) -> Layer {
    layer_of_word(switches::value(k).as_deref(), layer(k))
}

fn layer_of_word(word: Option<&str>, from: Layer) -> Layer {
    match word.and_then(idn_common::text::parse_on_off) {
        Some(_) => from,
        None => Layer::Default,
    }
}

/// The folder `idn-site-manager` runs in, from its command line before it is parsed
/// (for [`load_settings_file`]): `--trust-dir DIR`, `--site-manager`'s
/// ([`node_folder`]), else [`crate::link::default_data_dir`].
pub fn folder_from_args(args: &[String]) -> PathBuf {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--trust-dir" => {
                if let Some(d) = it.next() {
                    return d.into();
                }
            }
            "--site-manager" => return node_folder(),
            _ => {}
        }
    }
    crate::link::default_data_dir()
}

/// The folder of a Site Manager the IDN Node runs (`--site-manager`):
/// `IDN_SITE_MANAGER_DIR`, else `site-manager` in the state folder.
pub fn node_folder() -> PathBuf {
    switches::value("IDN_SITE_MANAGER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| idn_common::paths::program_dir("site-manager"))
}

/// The site's passphrase, with which machines join by themselves, from the environment
/// (`IDN_PASSPHRASE`; empty: none): the one place every start path reads it.
pub fn passphrase() -> Option<String> {
    switches::value("IDN_PASSPHRASE").filter(|p| !p.is_empty())
}

/// IDN Voice's HTTPS address for handsets (`IDN_VOICE_HTTPS`, §SM.12): `ADDR:PORT`, a
/// bare `PORT` (every address) or `off`; unset, every address (IPv6 and IPv4) on the
/// API's port plus one (`api_port`; none: 29203). A value that is none of these is an
/// error, as every other listening setting's ([`crate::link::address`]).
pub fn voice_https(api_port: Option<u16>) -> io::Result<Option<SocketAddr>> {
    let port = api_port
        .and_then(|p| p.checked_add(1))
        .unwrap_or(idn_common::ports::SITE_VOICE);
    let default = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
    if let Some(p) = switches::value("IDN_VOICE_HTTPS").and_then(|v| v.trim().parse::<u16>().ok()) {
        return Ok(Some(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, p))));
    }
    address("IDN_VOICE_HTTPS", &default.to_string())
}

/// Whether `IDN_VOICE` says that Voice runs in a program of its own.
fn voice_elsewhere() -> bool {
    switches::value("IDN_VOICE").is_some_and(|v| v.trim().eq_ignore_ascii_case("elsewhere"))
}

/// The most addresses in `IDN_DISCOVERY_PUBLIC`.
const DISCOVERY_PUBLIC_MOST: usize = 8;

/// Where the discovery server is reached besides its own addresses
/// (`IDN_DISCOVERY_PUBLIC`): `text`'s addresses in numbers, comma separated, one with no
/// port at the usual one. One that isn't such an address is an error.
fn discovery_public(text: &str) -> io::Result<Vec<SocketAddr>> {
    let bad = |what: &str| idn_common::err::other(format_args!("IDN_DISCOVERY_PUBLIC: {what}"));
    let mut out = Vec::new();
    for a in text.split(',').map(str::trim).filter(|a| !a.is_empty()) {
        let at = a
            .parse::<SocketAddr>()
            .or_else(|_| {
                a.parse::<std::net::IpAddr>()
                    .map(|ip| SocketAddr::new(ip, idn_open_protocol::discovery::ds::DEFAULT_PORT))
            })
            .ok()
            .filter(|a| !a.ip().is_unspecified() && a.port() != 0)
            .ok_or_else(|| {
                bad(&format!(
                    "{a:?} is not an address in numbers (address[:port])"
                ))
            })?;
        if !out.contains(&at) {
            out.push(at);
        }
    }
    if out.len() > DISCOVERY_PUBLIC_MOST {
        return Err(bad(&format!("at most {DISCOVERY_PUBLIC_MOST} addresses")));
    }
    Ok(out)
}

/// The command line's settings, over every other layer.
#[derive(Debug, Clone, Default)]
pub struct CommandLine {
    /// `--http-port N`: the link component's HTTP port (the address `IDN_HTTP`'s).
    pub http_port: Option<u16>,
    /// `--quic-port N|off`: its QUIC port (`None` inside: off).
    pub quic_port: Option<Option<u16>>,
}

/// The Site Manager's settings, each with its layer.
#[derive(Debug, Clone)]
pub struct SmConfig {
    /// The folder.
    pub dir: PathBuf,
    /// The link component's HTTP address (`--http-port`, `IDN_HTTP`, [`DEFAULT_HTTP`]).
    pub http: Setting<SocketAddr>,
    /// The QUIC links' address, `None` for off (`--quic-port`, `IDN_QUIC`,
    /// [`DEFAULT_QUIC`]).
    pub quic: Setting<Option<SocketAddr>>,
    /// The addresses tokens give machines (`IDN_PUBLIC_URLS`, none by default).
    pub public_urls: Setting<Vec<String>>,
    /// Where the discovery server is reached besides its own addresses
    /// (`IDN_DISCOVERY_PUBLIC`, none by default).
    pub discovery_public: Setting<Vec<SocketAddr>>,
    /// The broker's TCP address (`IDN_MQTT`, else `mqtt.json`'s when on, else off).
    pub mqtt: Setting<Option<SocketAddr>>,
    /// `IDN_MQTT_COMMANDS` (off by default).
    pub mqtt_commands: Setting<bool>,
    /// IDN Voice at `/voice` (`IDN_VOICE`; on by default, off for a sidecar).
    pub voice: Setting<bool>,
    /// It runs in a program of its own, `idn-voice-server` (`IDN_VOICE=elsewhere`, which also
    /// turns [`voice`](Self::voice) on).
    pub voice_elsewhere: bool,
    /// Text messages in it (`IDN_MESSAGING`): `None` as `voice`; on with Voice off, messages
    /// alone.
    pub messaging: Setting<Option<bool>>,
    /// IDN Voice's HTTPS for handsets ([`voice_https`]; its default port follows the
    /// API's, so it is worked out again when Voice starts: here it is checked).
    pub voice_https: Setting<Option<SocketAddr>>,
}

impl SmConfig {
    /// The settings of the Site Manager in `dir` (a sidecar's when `sidecar`), the command
    /// line's over the rest.
    pub fn load(dir: &Path, cli: &CommandLine, sidecar: bool) -> io::Result<SmConfig> {
        let mut http = Setting {
            value: setting("IDN_HTTP", DEFAULT_HTTP)
                .parse::<SocketAddr>()
                .map_err(|e| idn_common::err::other(format_args!("IDN_HTTP: {e}")))?,
            from: layer("IDN_HTTP"),
        };
        if let Some(p) = cli.http_port {
            http.value.set_port(p);
            http.from = Layer::CommandLine;
        }
        let mut quic = Setting {
            value: address("IDN_QUIC", DEFAULT_QUIC)?,
            from: layer("IDN_QUIC"),
        };
        if let Some(p) = cli.quic_port {
            quic.from = Layer::CommandLine;
            quic.value = p.map(|p| {
                let mut a = quic
                    .value
                    .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], p)));
                a.set_port(p);
                a
            });
        }
        let mqtt = match address("IDN_MQTT", "off")? {
            Some(a) => Setting {
                value: Some(a),
                from: layer("IDN_MQTT"),
            },
            None if layer("IDN_MQTT") != Layer::Default => Setting {
                value: None,
                from: layer("IDN_MQTT"),
            },
            None => match crate::mqtt_site::saved_listen(dir) {
                Some(a) => Setting {
                    value: Some(a),
                    from: Layer::Api,
                },
                None => Setting {
                    value: None,
                    from: Layer::Default,
                },
            },
        };
        Ok(SmConfig {
            dir: dir.to_owned(),
            http,
            quic,
            public_urls: Setting {
                value: public_urls(),
                from: layer("IDN_PUBLIC_URLS"),
            },
            discovery_public: Setting {
                value: discovery_public(&setting("IDN_DISCOVERY_PUBLIC", ""))?,
                from: layer("IDN_DISCOVERY_PUBLIC"),
            },
            mqtt,
            mqtt_commands: Setting {
                value: on_off("IDN_MQTT_COMMANDS", false),
                from: on_off_layer("IDN_MQTT_COMMANDS"),
            },
            voice: if voice_elsewhere() {
                Setting {
                    value: true,
                    from: layer("IDN_VOICE"),
                }
            } else {
                Setting {
                    value: on_off("IDN_VOICE", !sidecar),
                    from: on_off_layer("IDN_VOICE"),
                }
            },
            voice_elsewhere: voice_elsewhere(),
            messaging: Setting {
                value: on_off_given("IDN_MESSAGING", "as Voice"),
                from: on_off_layer("IDN_MESSAGING"),
            },
            voice_https: Setting {
                value: voice_https(None)?,
                from: layer("IDN_VOICE_HTTPS"),
            },
        })
    }

    /// The broker's address the link component is to turn on: the layers' only
    /// (`mqtt.json`'s the API turns on itself).
    pub fn mqtt_to_start(&self) -> Option<SocketAddr> {
        self.mqtt.value.filter(|_| self.mqtt.from != Layer::Api)
    }

    /// The link component (§SM.2.5) of a full Site Manager: these settings, the API key
    /// (`IDN_API_KEY`, else kept in `<folder>/api.key`) and the link's own
    /// ([`crate::link::server::Config::link_from_env`]: `IDN_QUIC_PUBLIC`, `IDN_STUN`,
    /// `IDN_PORTMAP`, the tunnel …).
    pub fn link_component(&self) -> io::Result<crate::host::LinkComponent> {
        use crate::link::server::{Config, Door, Listen};
        let server = Config {
            data_dir: self.dir.clone(),
            door: self.quic.value.map_or(Door::None, Door::Own),
            listen: Listen {
                public_urls: self.public_urls.value.clone(),
                mqtt: self.mqtt_to_start(),
                mqtt_commands: self.mqtt_commands.value,
                http: Some(self.http.value),
                ..Listen::default()
            },
            ..Config::default()
        }
        .link_from_env()?;
        Ok(crate::host::LinkComponent {
            http: self.http.value,
            api_key: crate::link::api_key(&self.dir, server.log_name.as_deref())?,
            server,
        })
    }

    /// The Site Manager's start settings ([`crate::host::Config`]) from these, as a
    /// service runs it: the default discovery and API ports, announced, the passphrase
    /// ([`passphrase`]) and site password from the environment, Voice as set, and `link`.
    /// The console's command line changes what it gives on top (`..` of this).
    pub fn host_config(&self, link: Option<crate::host::LinkComponent>) -> crate::host::Config {
        crate::host::Config {
            dir: self.dir.clone(),
            passphrase: passphrase(),
            discovery_port: idn_open_protocol::discovery::ds::DEFAULT_PORT,
            discovery_public: self.discovery_public.value.clone(),
            api_port: Some(crate::PANEL_PORT),
            announce: true,
            open_new_site: None,
            password: crate::env_site_password(),
            restored: false,
            host: None,
            node: None,
            voice: self.voice.value,
            voice_elsewhere: self.voice_elsewhere,
            voice_https: None,
            messaging: self.messaging.value,
            programs_dir: None,
            log_name: None,
            link,
        }
    }

    /// One line for the log: each setting with the layer it came from.
    pub fn describe(&self) -> String {
        fn addr(a: Option<SocketAddr>) -> String {
            a.map_or("off".into(), |a| a.to_string())
        }
        format!(
            "settings: HTTP {} ({}), QUIC {} ({}), MQTT {} ({}), Voice {} ({}), \
             messaging {} ({}), public URLs {} ({})",
            self.http.value,
            self.http.from.as_str(),
            addr(self.quic.value),
            self.quic.from.as_str(),
            addr(self.mqtt.value),
            self.mqtt.from.as_str(),
            match (self.voice.value, self.voice_elsewhere) {
                (true, true) => "elsewhere",
                (true, false) => "on",
                (false, _) => "off",
            },
            self.voice.from.as_str(),
            if self.messaging.value.unwrap_or(self.voice.value) {
                "on"
            } else {
                "off"
            },
            self.messaging.from.as_str(),
            if self.public_urls.value.is_empty() {
                "none".to_owned()
            } else {
                self.public_urls.value.join(", ")
            },
            self.public_urls.from.as_str(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_file_lines() {
        let got = parse_settings(
            "# a comment\nIDN_HTTP = 0.0.0.0:9000\nIDN_DATA=/elsewhere\nPATH=/bin\n\
             IDN_QUIC=off\nnot a setting\n",
        );
        assert_eq!(
            got,
            vec![
                ("IDN_HTTP".to_owned(), "0.0.0.0:9000".to_owned()),
                ("IDN_QUIC".to_owned(), "off".to_owned()),
            ]
        );
    }

    /// Addresses in numbers, the usual port where none is given; anything else stops the
    /// start.
    #[test]
    fn where_the_discovery_server_is_reached_besides() {
        let of = |t: &str| {
            let l = discovery_public(t)?;
            io::Result::Ok(l.iter().map(SocketAddr::to_string).collect::<Vec<_>>())
        };
        assert!(of("").unwrap().is_empty());
        assert_eq!(
            of(" 192.0.2.5 , 192.0.2.5:5959,192.0.2.6:15959,2001:db8::5").unwrap(),
            ["192.0.2.5:5959", "192.0.2.6:15959", "[2001:db8::5]:5959"]
        );
        for bad in ["hall.example", "192.0.2.5:0", "0.0.0.0", "192.0.2.5:x"] {
            let e = of(bad).unwrap_err().to_string();
            assert!(e.contains("IDN_DISCOVERY_PUBLIC"), "{bad}: {e}");
        }
        let many: Vec<String> = (1..=9).map(|n| format!("192.0.2.{n}")).collect();
        assert!(of(&many.join(",")).is_err());
    }

    #[test]
    fn the_folder_from_the_command_line() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            folder_from_args(&a(&["--panel-port", "1", "--trust-dir", "/x"])),
            PathBuf::from("/x")
        );
        assert_eq!(folder_from_args(&a(&["--site-manager"])), node_folder());
        assert_eq!(
            folder_from_args(&a(&["--no-link"])),
            crate::link::default_data_dir()
        );
    }

    #[test]
    fn the_command_line_wins() {
        let dir = std::env::temp_dir().join(format!("idn-sm-config-{}", std::process::id()));
        let cli = CommandLine {
            http_port: Some(29999),
            quic_port: Some(None),
        };
        let c = SmConfig::load(&dir, &cli, false).unwrap();
        assert_eq!(c.http.value.port(), 29999);
        assert_eq!(c.http.from, Layer::CommandLine);
        assert_eq!((c.quic.value, c.quic.from), (None, Layer::CommandLine));
        let c = SmConfig::load(
            &dir,
            &CommandLine {
                http_port: None,
                quic_port: Some(Some(29998)),
            },
            true,
        )
        .unwrap();
        assert_eq!(c.quic.value.map(|a| a.port()), Some(29998));
    }

    /// A word that is neither on nor off is the default's, and said to be.
    #[test]
    fn an_on_off_setting_not_understood_is_the_default() {
        let env = Layer::Environment;
        assert_eq!(layer_of_word(Some("off"), env), env);
        assert_eq!(layer_of_word(Some(" Yes "), env), env);
        assert_eq!(layer_of_word(Some("offf"), env), Layer::Default);
        assert_eq!(layer_of_word(None, Layer::Default), Layer::Default);
    }

    /// `IDN_MESSAGING` not understood counts as not given: as Voice, and from the defaults
    /// (the start line said it came from the environment).
    #[test]
    fn a_messaging_word_not_understood_is_as_voice() {
        let dir = std::env::temp_dir().join(format!("idn-sm-config-msg-{}", std::process::id()));
        let load = |word: &str| {
            // SAFETY: a test's process of its own (nextest); nothing else reads it meanwhile.
            unsafe { std::env::set_var("IDN_MESSAGING", word) };
            let m = SmConfig::load(&dir, &CommandLine::default(), false)
                .unwrap()
                .messaging;
            (m.value, m.from)
        };
        assert_eq!(load("offf"), (None, Layer::Default));
        assert_eq!(load("off"), (Some(false), Layer::Environment));
        // SAFETY: as above.
        unsafe { std::env::remove_var("IDN_MESSAGING") };
    }

    #[test]
    fn mqtt_json_is_below_the_layers() {
        let dir = std::env::temp_dir().join(format!("idn-sm-config-mqtt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("mqtt.json"),
            r#"{"on": true, "listen": "127.0.0.1:18830"}"#,
        )
        .unwrap();
        let c = SmConfig::load(&dir, &CommandLine::default(), false).unwrap();
        if layer("IDN_MQTT") == Layer::Default {
            assert_eq!(c.mqtt.value, Some("127.0.0.1:18830".parse().unwrap()));
            assert_eq!(c.mqtt.from, Layer::Api);
            assert_eq!(c.mqtt_to_start(), None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
