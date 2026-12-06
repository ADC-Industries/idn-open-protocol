//! The Site Manager's link component (spec/extensions/idn-site-manager.md, idn-link.md):
//! machines reaching the site from outside over the link (QUIC and WebSocket), enrolment
//! by token, what they send kept and handed on (the MQTT broker, or a sidecar's event
//! stream, idn-site-manager-sidecar.md), and the HTTP API under `/api/…` with the link's
//! WebSocket (`/idn/link`), `/healthz`, `/mqtt`, `/voice` and the screen viewer.
//!
//! Inside the Site Manager ([`crate::host`]) it shares the site authority, the folder and
//! the MQTT broker, the store, the users and Voice; on its own (a sidecar, tenants, the
//! napi binding) it is the whole Site Manager.

pub mod ddns;
pub mod http;
pub mod server;
pub mod tenants;
pub mod tunnel;

use idn_common::switches;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// The Site Manager's folder when nothing names one: `IDN_DATA`, else the service's
/// (`/var/lib/idn-site-manager`; Windows `%ProgramData%\IDN Site Manager`), §SM.2.1.
pub fn default_data_dir() -> PathBuf {
    if let Some(d) = switches::value("IDN_DATA").filter(|d| !d.trim().is_empty()) {
        return d.trim().into();
    }
    #[cfg(windows)]
    {
        idn_common::service::program_data("IDN Site Manager")
    }
    #[cfg(not(windows))]
    {
        "/var/lib/idn-site-manager".into()
    }
}

/// Setting `k` (a registered switch), else `d`.
pub fn setting(k: &str, d: &str) -> String {
    switches::value(k)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| d.to_owned())
}

/// A listening address setting, else `d`: `off` (or `none`) for none.
pub fn address(k: &str, d: &str) -> io::Result<Option<SocketAddr>> {
    match setting(k, d).trim() {
        "none" => Ok(None),
        v if switches::says_off(v) => Ok(None),
        a => a
            .parse()
            .map(Some)
            .map_err(|e| idn_common::err::other(format_args!("{k}: {e}"))),
    }
}

/// A setting that is on or off, its default `d` (a word not understood: `d` too).
pub fn on_off(k: &str, d: bool) -> bool {
    switches::value(k)
        .and_then(|v| idn_common::text::parse_on_off(&v))
        .unwrap_or(d)
}

/// `IDN_PUBLIC_URLS`: the addresses tokens give machines, comma separated.
pub fn public_urls() -> Vec<String> {
    setting("IDN_PUBLIC_URLS", "")
        .split(',')
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty())
        .collect()
}

/// The application's API key for `/api/…`: `IDN_API_KEY`, else the one kept in
/// `<dir>/api.key`, made the first time.
pub fn api_key(dir: &Path) -> io::Result<String> {
    match switches::value("IDN_API_KEY").filter(|k| !k.trim().is_empty()) {
        Some(k) => Ok(k.trim().to_owned()),
        None => kept_api_key(dir),
    }
}

/// The API key kept in `<dir>/api.key`, made the first time.
pub fn kept_api_key(dir: &Path) -> io::Result<String> {
    let path = dir.join("api.key");
    match std::fs::read_to_string(&path) {
        Ok(k) if !k.trim().is_empty() => Ok(k.trim().to_owned()),
        // There but unreadable: an error, not a new key made over the one the applications
        // have.
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(idn_common::err::other(
            format_args!("{}: {e}", path.display()),
        )),
        _ => {
            std::fs::create_dir_all(dir)?;
            let k = idn_open_protocol::random::token_hex(32);
            idn_open_protocol::trust::pki::write_private(&path, k.as_bytes())?;
            idn_open_protocol::log::log(&format!(
                "site manager: API key made and kept in {}",
                path.display()
            ));
            Ok(k)
        }
    }
}

/// The link component's settings from the environment for the Site Manager in `dir`
/// (§SM.2.1, §SM.2.5): `IDN_HTTP` (0.0.0.0:8080), `IDN_QUIC` (QUIC links; 0.0.0.0:29206
/// unless set, `off` for none: as a sidecar's), `IDN_PUBLIC_URLS`, `IDN_API_KEY` (else
/// kept in `<dir>/api.key`), `IDN_MQTT` (the broker's TCP port: turns the broker on there;
/// off unless set), `IDN_MQTT_COMMANDS`, and the link's
/// ([`server::Config::link_from_env`]: `IDN_QUIC_PUBLIC`, `IDN_STUN`, `IDN_PORTMAP`, …).
/// (Voice is the Site Manager's own: `IDN_VOICE`, [`crate::host::Config::voice`].)
pub fn component_from_env(dir: &Path) -> io::Result<crate::host::LinkComponent> {
    let http: SocketAddr = setting("IDN_HTTP", "0.0.0.0:8080")
        .parse()
        .map_err(|e| idn_common::err::other(format_args!("IDN_HTTP: {e}")))?;
    let server = server::Config {
        data_dir: dir.to_owned(),
        quic: address("IDN_QUIC", "0.0.0.0:29206")?,
        public_urls: public_urls(),
        mqtt: address("IDN_MQTT", "off")?,
        mqtt_commands: on_off("IDN_MQTT_COMMANDS", false),
        ..server::Config::default()
    }
    .link_from_env()?;
    Ok(crate::host::LinkComponent {
        http,
        api_key: api_key(dir)?,
        server,
    })
}

/// The folder holds the site CA, token secrets and logins: this user's alone (Windows:
/// `fsutil::lock_down_dir`, the service's at each start). A link there is followed
/// (systemd's `DynamicUser` + `StateDirectory` make the folder a link into
/// /var/lib/private, owned by the service's user: narrowed, no line). A folder another
/// account owns: used as it is, and said so.
pub fn private_volume(data: &Path) -> io::Result<()> {
    match idn_common::fsutil::private_dir(data) {
        Ok(true) => {}
        Ok(false) => idn_open_protocol::log::log(&format!(
            "site manager: {}: another account's folder: its access left as it is",
            data.display()
        )),
        Err(e) => {
            idn_open_protocol::log::log(&format!(
                "site manager: {}: not made private: {e}",
                data.display()
            ));
            std::fs::create_dir_all(data)?;
        }
    }
    Ok(())
}
