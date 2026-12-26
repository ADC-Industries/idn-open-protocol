//! The QUIC door endpoints in this process may share (`openDoor`, `closeDoor`): one UDP
//! port on which each endpoint started with `quic: 'shared'` takes its machines' QUIC
//! links, told apart by its site's name. One at a time in a process. It runs on a runtime
//! of its own, made the first time a door is opened: an endpoint's runtime ends with the
//! endpoint, the door outlives them.

use crate::{js_err, js_fault};
use idn_common::code::{Code, said_as};
use idn_common::sync::LockOk as _;
use idn_site_manager::link::server::{DoorOptions, OffSite, SharedDoor};
use napi_derive::napi;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// What `openDoor(addr, options)` takes besides the address (index.d.ts `DoorOptions`).
#[napi(object)]
pub struct DoorOpenOptions {
    /// Where machines on the WebSocket may reach the door: `host:port` addresses (as
    /// forwarded, a VPN's), in the order they try them, at most 8. Taken as any value so
    /// that one that isn't a list of texts is refused with a message of its own.
    pub quic_public: Option<serde_json::Value>,
    /// STUN servers for hole punching; empty: none. Unless set, the engine's defaults.
    pub stun: Option<Vec<String>>,
    /// Connections being set up at once for one endpoint's site: 16 unless set (1 to
    /// `handshakes`). One more is told to try again soon.
    pub handshakes_per_site: Option<u32>,
    /// Connections being set up at once in all: 64 unless set (1 to 4096).
    pub handshakes: Option<u32>,
}

/// The door open now, and how many endpoints use it.
struct Open {
    door: Arc<SharedDoor>,
    users: Arc<AtomicUsize>,
}

/// The process's door, while open.
static DOOR: Mutex<Option<Open>> = Mutex::new(None);

/// Held by `openDoor()` and `closeDoor()` for as long as they run: a door opened while the
/// one before still closes waits for it. (The port was still bound, and the open refused
/// `in_use`, though no door was open.)
static CHANGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The door's runtime, made the first time one is opened and kept for the process.
fn runtime() -> napi::Result<&'static tokio::runtime::Runtime> {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(rt) = RT.get() {
        return Ok(rt);
    }
    let rt = idn_common::runtime::Builder::workers(1)
        .name("idn-door")
        .build()
        .map_err(js_err)?;
    // (Two first calls at once: one runtime kept, the other dropped unused.)
    Ok(RT.get_or_init(|| rt))
}

/// One endpoint's use of the door, held while it runs: counted, so that `closeDoor()`
/// is refused meanwhile.
pub(crate) struct DoorUse {
    door: Arc<SharedDoor>,
    users: Arc<AtomicUsize>,
}

impl DoorUse {
    /// The door.
    pub(crate) fn door(&self) -> Arc<SharedDoor> {
        self.door.clone()
    }
}

impl Drop for DoorUse {
    fn drop(&mut self) {
        self.users.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The door, taken by an endpoint starting with `quic: 'shared'`; refused when none is
/// open.
pub(crate) fn take_use() -> napi::Result<DoorUse> {
    let slot = DOOR.lock_ok();
    let Some(open) = slot.as_ref() else {
        return Err(js_err(Code::NotRunning.why(
            "quic: 'shared': no door is open in this process (openDoor() first)",
        )));
    };
    open.users.fetch_add(1, Ordering::AcqRel);
    Ok(DoorUse {
        door: open.door.clone(),
        users: open.users.clone(),
    })
}

/// Opens the door endpoints in this process may share, on UDP `addr`
/// (`0.0.0.0:29206`). One at a time: a second call while one is open rejects. Resolves to
/// `{addr}`, the address it is bound to.
#[napi]
pub async fn open_door(
    addr: String,
    options: Option<DoorOpenOptions>,
) -> napi::Result<serde_json::Value> {
    crate::install_logger();
    let at: SocketAddr = addr
        .trim()
        .parse()
        .map_err(|e| js_err(format!("openDoor: {addr:?}: {e} (an ip:port)")))?;
    let o = options.unwrap_or(DoorOpenOptions {
        quic_public: None,
        stun: None,
        handshakes_per_site: None,
        handshakes: None,
    });
    let mut off_site = OffSite {
        quic_public: crate::endpoint::quic_public_option(o.quic_public)?,
        ..OffSite::default()
    };
    if let Some(s) = o.stun {
        off_site.stun = s.into_iter().filter(|s| !s.trim().is_empty()).collect();
    }
    let mut opts = DoorOptions::default();
    if let Some(n) = o.handshakes {
        opts.handshakes = n as usize;
    }
    if let Some(n) = o.handshakes_per_site {
        opts.handshakes_per_site = n as usize;
    }
    let rt = runtime()?;
    let _one = CHANGING.lock().await;
    // Under the slot's lock from the check to the door kept: two calls at once open one.
    // (Opening is quick: the socket bound, its tasks started.)
    let mut slot = DOOR.lock_ok();
    if slot.is_some() {
        return Err(js_err(
            Code::Conflict.why("openDoor: a door is open already (one per process)"),
        ));
    }
    let _in = rt.enter();
    let door = SharedDoor::open(at, off_site, opts)
        .map_err(|e| js_err(said_as(&e, format_args!("openDoor: {e}"))))?;
    let bound = door.local_addr().map_err(js_err)?;
    *slot = Some(Open {
        door,
        users: Arc::new(AtomicUsize::new(0)),
    });
    Ok(serde_json::json!({ "addr": bound.to_string() }))
}

/// Closes the door: the router's mapping deleted (1 s at most), then the port. Rejects
/// while an endpoint uses it (close them first); resolves at once when none is open.
#[napi]
pub async fn close_door() -> napi::Result<()> {
    let _one = CHANGING.lock().await;
    let door = {
        let mut slot = DOOR.lock_ok();
        match slot.as_ref() {
            None => return Ok(()),
            Some(open) => {
                let n = open.users.load(Ordering::Acquire);
                if n > 0 {
                    return Err(js_err(Code::InUse.why(format!(
                        "closeDoor: {n} endpoint(s) use the door: close them first"
                    ))));
                }
            }
        }
        slot.take().map(|o| o.door)
    };
    if let Some(door) = door {
        let task = runtime()?.spawn(async move { door.shutdown().await });
        task.await.map_err(js_fault)?;
    }
    Ok(())
}
