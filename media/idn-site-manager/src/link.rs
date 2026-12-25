//! The Site Manager's link component (spec/extensions/idn-site-manager.md, idn-link.md):
//! machines reaching the site from outside over the link (QUIC and WebSocket), enrolment
//! by token, what they send kept and handed on (the MQTT broker, or a sidecar's event
//! stream, idn-site-manager-sidecar.md), and the HTTP API under `/api/…` with the link's
//! WebSocket (`/idn/link`), `/healthz`, `/mqtt` and `/voice`.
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
use idn_common::sync::LockOk as _;
use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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

/// A setting that is on or off, its default `d`; a word not understood is `d` too, said in
/// the log once for each setting ([`crate::config::on_off_layer`] tells the layer it came
/// from). (It was passed over unsaid.)
pub fn on_off(k: &str, d: bool) -> bool {
    on_off_given(k, if d { "on" } else { "off" }).unwrap_or(d)
}

/// [`on_off`] for a setting whose default is another's: `None` when it isn't given, or its
/// word isn't understood (said once, with `default`, what then counts).
pub fn on_off_given(k: &str, default: &str) -> Option<bool> {
    static SAID: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let v = switches::value(k).filter(|v| !v.trim().is_empty())?;
    let word = idn_common::text::parse_on_off(&v);
    if word.is_none() && SAID.lock_ok().insert(k.to_owned()) {
        idn_common::log::log_or_stderr(&format!(
            "site manager: {k}: neither on nor off; the default is used ({default})"
        ));
    }
    word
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
/// `<dir>/api.key`, made the first time ([`kept_api_key`], its line after `log_name`).
pub fn api_key(dir: &Path, log_name: Option<&str>) -> io::Result<String> {
    match switches::value("IDN_API_KEY").filter(|k| !k.trim().is_empty()) {
        Some(k) => Ok(k.trim().to_owned()),
        None => kept_api_key(dir, log_name),
    }
}

/// The API key kept in `<dir>/api.key`, made the first time (said, after `log_name` when
/// there is one: the link server's `Config::log_name`).
pub fn kept_api_key(dir: &Path, log_name: Option<&str>) -> io::Result<String> {
    let path = dir.join("api.key");
    match std::fs::read_to_string(&path) {
        Ok(k) if !k.trim().is_empty() => Ok(k.trim().to_owned()),
        // There but unreadable: an error, not a new key made over the one the applications
        // have.
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(idn_common::err::other(format_args!(
            "{}: {e}",
            path.display()
        ))),
        _ => {
            std::fs::create_dir_all(dir)?;
            let k = idn_open_protocol::random::token_hex(32);
            idn_common::fsutil::write_private(&path, k.as_bytes())?;
            server::log_as(
                log_name,
                &format!("site manager: API key made and kept in {}", path.display()),
            );
            Ok(k)
        }
    }
}

/// The folder holds the site CA, token secrets and logins: this user's alone (Windows:
/// `fsutil::lock_down_dir`, the service's at each start). A link there is followed
/// (systemd's `DynamicUser` + `StateDirectory` make the folder a link into
/// /var/lib/private, owned by the service's user: narrowed, no line). A folder another
/// account owns: used as it is, and said so (after `log_name` when there is one: the link
/// server's `Config::log_name`).
pub fn private_volume(data: &Path, log_name: Option<&str>) -> io::Result<()> {
    match idn_common::fsutil::private_dir(data) {
        Ok(true) => {}
        Ok(false) => server::log_as(
            log_name,
            &format!(
                "site manager: {}: another account's folder: its access left as it is",
                data.display()
            ),
        ),
        Err(e) => {
            server::log_as(
                log_name,
                &format!("site manager: {}: not made private: {e}", data.display()),
            );
            std::fs::create_dir_all(data)?;
        }
    }
    // Temporary files a write left behind (stopped mid-write): cleared.
    idn_common::fsutil::remove_stale_temps_once(data);
    Ok(())
}
