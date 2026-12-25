//! Direct links between two machines of the site (idn-link.md §L.4.6), shared in
//! [`idn_link::direct`]: here the running Node's own, asking through its link and taking
//! the Site Manager's offers for its sources; made at its start, gone at its stop.

use crate::link::handle::LinkHandle;
use crate::refused::{Code, link_payload};
use idn_common::sync::LockOk as _;
pub use idn_link::direct::*;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// The running Node's direct links (the last one started). (Set once for the process, they
/// kept the first Node's link: one started again in the process had no direct path.)
static DIRECT: Mutex<Option<Arc<Direct>>> = Mutex::new(None);

/// A Node's direct links while it runs ([`start`]); dropped, they end.
#[must_use = "dropped, the direct links end"]
pub struct Started(Arc<Direct>);

impl Drop for Started {
    fn drop(&mut self) {
        {
            let mut now = DIRECT.lock_ok();
            // (Not those of a Node started since.)
            if now.as_ref().is_some_and(|d| Arc::ptr_eq(d, &self.0)) {
                *now = None;
            }
        }
        self.0.stop();
    }
}

/// Starts direct links for this Node, in place of an earlier one's: with its link, it asks
/// for paths; with or without one, it takes the Site Manager's offers for its sources.
pub fn start(link: Option<LinkHandle>) -> Started {
    put(Direct::with(link.map(|l| asker(move || l.client()))))
}

/// `d` as the running Node's.
fn put(d: Arc<Direct>) -> Started {
    *DIRECT.lock_ok() = Some(d.clone());
    Started(d)
}

/// The running Node's direct links.
pub fn get() -> Option<Arc<Direct>> {
    DIRECT.lock_ok().clone()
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A link that answers nothing.
    struct Silent;

    impl Asker for Silent {
        fn ask(&self, _body: Vec<u8>) -> AskFuture {
            Box::pin(async { Err(io::Error::other("no answer")) })
        }

        fn stun(&self) -> StunFuture {
            Box::pin(async { Vec::new() })
        }
    }

    /// Each Node started has direct links of its own: one with a link after one without
    /// asks through it, none of an earlier one's ports are left, and none are there once it
    /// has stopped. An earlier one's stop leaves a later one's alone.
    #[test]
    fn each_node_started_has_its_own_direct_links() {
        let to: SocketAddr = "192.0.2.7:5000".parse().unwrap();
        assert!(open(to).is_err(), "none started");
        let first = start(None);
        assert!(open(to).is_err(), "no link");
        let second = put(Direct::with(Some(Box::new(Silent))));
        drop(first);
        open(to).expect("a port, through the second one's link");
        assert_eq!(state(to), Some((false, None)));
        drop(second);
        assert!(get().is_none() && state(to).is_none());
        let third = put(Direct::with(Some(Box::new(Silent))));
        assert_eq!(state(to), None, "none of the one before's ports");
        drop(third);
    }
}
