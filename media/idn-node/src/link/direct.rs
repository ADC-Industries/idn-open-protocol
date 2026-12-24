//! Direct links between two machines of the site (idn-link.md §L.4.6), shared in
//! [`idn_link::direct`]: here the Node's one instance, asking through its link and taking
//! the Site Manager's offers for its sources.

use crate::link::handle::LinkHandle;
use crate::refused::{Code, link_payload};
pub use idn_link::direct::*;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

static DIRECT: OnceLock<Arc<Direct>> = OnceLock::new();

/// Starts direct links for this Node (once): with its link, it asks for paths; with or
/// without one, it takes the Site Manager's offers for its sources.
pub fn start(link: Option<LinkHandle>) -> Arc<Direct> {
    DIRECT
        .get_or_init(|| Direct::with(link.map(|l| asker(move || l.client()))))
        .clone()
}

/// The direct links, once started.
pub fn get() -> Option<Arc<Direct>> {
    DIRECT.get().cloned()
}

/// A port on this machine for the source at `to` on another machine of the site (the
/// same one again for the same `to`): `(address, worked, error)`.
pub fn open(to: SocketAddr) -> io::Result<SocketAddr> {
    let d = get().ok_or_else(|| Code::NoLink.io("this machine has no site link"))?;
    d.open(to)
}

/// How the port for `to` is doing: `(worked, last error)`; `None`: no such port.
pub fn state(to: SocketAddr) -> Option<(bool, Option<String>)> {
    get()?.state(to)
}

/// The Site Manager's offer of a path from another machine to a source here (its
/// [`DIRECT_OFFER`](idn_link::punch::DIRECT_OFFER)): answered `(status, {"addr"})`.
pub async fn offered(payload: &[u8]) -> (u8, Vec<u8>) {
    let Some(d) = get() else {
        return (
            idn_link::wire::ST_REFUSED,
            link_payload(Code::Unsupported.why("this machine's Node takes no direct links")),
        );
    };
    d.offered(payload).await
}
