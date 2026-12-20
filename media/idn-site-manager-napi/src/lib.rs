//! IDN Site Manager inside a Node.js process (spec/extensions/idn-site-manager-napi.md):
//! the sidecar's engine and API (idn-site-manager-sidecar.md) as a napi-rs addon, so an
//! application on Node.js runs its endpoint in process instead of beside it.
//!
//! The native side is small on purpose: an endpoint (start, a request to the engine's own
//! API, close), its event stream (next, ack, reject) and a few functions. The typed methods
//! live in `index.js` / `index.d.ts`, each one a request to the same routes the sidecar
//! serves, so both have the same rules, checks, audit and errors.

use idn_open_protocol::log::Format;
use napi_derive::napi;

mod endpoint;
mod stream;

pub use endpoint::{EndpointOptions, NativeEndpoint};
pub use stream::NativeStream;

/// The engine's log lines as JSON lines on stdout, as the sidecar writes them (`{"level",
/// "msg", "name", "time"}`, what pino-based collectors read): the addon's default.
fn json() -> Format {
    Format::Json {
        name: "idn-site-manager".to_owned(),
    }
}

/// The default set once, before any engine starts or a mode is chosen: a later
/// [`set_log_mode`] isn't undone by an endpoint started after it.
static DEFAULT_SET: std::sync::Once = std::sync::Once::new();

/// Installs the shared logger as the engine's, JSON lines unless a mode was chosen (the
/// engine's logger is process-wide, so this is too; the first one installed in a process
/// stays).
pub(crate) fn install_logger() {
    DEFAULT_SET.call_once(|| idn_open_protocol::log::set_format(json()));
}

/// Where the engine's log lines go, for the whole process: `json` (JSON lines on stdout,
/// the default), `plain` (plain lines on stderr) or `off`.
#[napi]
pub fn set_log_mode(mode: String) -> napi::Result<()> {
    let f = match mode.as_str() {
        "json" => json(),
        "plain" => Format::Plain,
        "off" => Format::Off,
        _ => {
            return Err(napi::Error::from_reason(
                "the log mode is json, plain or off",
            ));
        }
    };
    install_logger();
    idn_open_protocol::log::set_format(f);
    Ok(())
}

/// Puts a snapshot back into a stopped endpoint's state folder (sidecar §SC.4.2): `replace`
/// empties the folder first, else it must be empty. The database gets a new stream id and
/// every unused enrolment token is voided. Refused, the folder left as it is, while an
/// endpoint on that folder runs, in this process or another (close it first), whatever
/// its store. For an endpoint whose store is the database file in the folder: one whose
/// store is in Postgres is restored by restoring the database (then marked restored), and
/// a folder whose database was moved there (`site.redb.moved`) is refused. Resolves to the
/// number of files copied.
#[napi]
pub async fn restore_snapshot(from: String, data_dir: String, replace: bool) -> napi::Result<i64> {
    let r = tokio::task::spawn_blocking(move || {
        idn_site_manager::link::server::sidecar::restore_snapshot(
            std::path::Path::new(&from),
            std::path::Path::new(&data_dir),
            replace,
        )
    })
    .await
    .map_err(js_err)?;
    r.map(|n| n as i64).map_err(js_err)
}

/// This addon's version: the engine's too (one version for the whole workspace).
#[napi]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// An error for JavaScript: its message.
pub(crate) fn js_err(e: impl std::fmt::Display) -> napi::Error {
    napi::Error::from_reason(e.to_string())
}
