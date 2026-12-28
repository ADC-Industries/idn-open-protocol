//! IDN Site Manager inside a Node.js process (spec/extensions/idn-site-manager-napi.md):
//! the sidecar's engine and API (idn-site-manager-sidecar.md) as a napi-rs addon, so an
//! application on Node.js runs its endpoint in process instead of beside it.
//!
//! The native side is small on purpose: an endpoint (start, a request to the engine's own
//! API, close), its event stream (next, ack, reject) and a few functions. The typed methods
//! live in `index.js` / `index.d.ts`, each one a request to the same routes the sidecar
//! serves, so both have the same rules, checks, audit and errors.

use idn_common::code::{Code, Refusal};
use idn_open_protocol::log::Format;
use napi_derive::napi;

mod door;
mod endpoint;
mod stream;

pub use door::{DoorOpenOptions, close_door, open_door};
pub use endpoint::{EndpointOptions, NativeEndpoint, RawAnswer, StoreOptions};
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
            return Err(js_err("the log mode is json, plain or off"));
        }
    };
    guarded(|| {
        install_logger();
        idn_open_protocol::log::set_format(f);
        Ok(())
    })
}

/// Puts a snapshot back into a stopped endpoint's state folder (sidecar §SC.4.2): `replace`
/// sets what is in the folder aside first, in it (`restore-pending.before-DATE-TIME`, kept until
/// you delete it; the log says where), else it must be empty. A copy that fails puts it back.
/// Voice's recordings that the snapshot doesn't hold stay in place. The database gets a new stream id and
/// every unused enrolment token is voided; the snapshot's named API keys are switched off
/// (make new ones), and its login tokens at the next start (people sign in again). Refused,
/// the folder left as it is, while an endpoint on that folder runs, in this process or
/// another (close it first), whatever its store. For an endpoint whose store is the database file in the folder: one whose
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
    .map_err(js_fault)?;
    r.map(|n| n as i64).map_err(js_err)
}

/// Marks an endpoint's store in Postgres restored, after its database was put back from a
/// backup and before the endpoint's next start (idn-store.md §ST.7): at that start the
/// stream gets a new id, every unused enrolment token is voided, and the backup's named API
/// keys and login tokens are switched off, as after a snapshot's restore. `store` is the endpoint's own `store` option (its URL and schema; nothing is
/// made, whatever `migrate` says). Refused while an endpoint runs on that schema, in this
/// process or another (close it first). Marking twice is marking once.
#[napi]
pub async fn mark_restored(store: endpoint::StoreOptions) -> napi::Result<()> {
    let pg = endpoint::pg_config(&store)?;
    let schema = pg.schema().to_owned();
    let r = tokio::task::spawn_blocking(move || {
        idn_store::Store::mark_restored(&idn_store::Backend::Postgres(pg))
    })
    .await
    .map_err(js_fault)?;
    r.map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => js_err(Code::InUse.why(format!(
            "the schema {schema:?} is in use by a running endpoint: close it first"
        ))),
        _ => js_err(e),
    })
}

/// IDN's programs folder for the whole process, where Voice looks for `idn-codec` (its
/// channels as sources, its IEM feeds) when an endpoint's Voice starts; unless set, the
/// folder of the process's executable (Node.js's). Once: `false` when another is set
/// already, which stays.
#[napi]
pub fn set_programs_dir(dir: String) -> napi::Result<bool> {
    if dir.trim().is_empty() {
        return Err(js_err("the programs folder is needed"));
    }
    Ok(idn_common::paths::set_programs_dir(
        std::path::PathBuf::from(dir.trim()),
    ))
}

/// This addon's version: the engine's too (one version for the whole workspace).
#[napi]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// What parts a native error's code from its words on their way to `index.js`, which makes
/// an `IdnError` of the two.
const CODE_END: char = '\u{1f}';

/// An error for JavaScript: its code (a text's alone is `bad_request`, an I/O error's the
/// one it carries or its kind says) and its words.
pub(crate) fn js_err(e: impl Into<Refusal>) -> napi::Error {
    let e = e.into();
    napi::Error::from_reason(format!("{}{CODE_END}{}", e.code.as_str(), e.text))
}

/// What `f` gives, called on JavaScript's own thread: a panic in it is an `internal` error
/// for the caller, its words in the log alone. (It ended the whole process: one can't leave
/// a function Node.js called.)
pub(crate) fn guarded<T>(f: impl FnOnce() -> napi::Result<T>) -> napi::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        Err(js_fault(
            "the endpoint failed on this call (its log says where)",
        ))
    })
}

/// [`js_err`] of the addon's own failure (a task that panicked).
pub(crate) fn js_fault(e: impl std::fmt::Display) -> napi::Error {
    js_err(Code::Internal.why(e.to_string()))
}
