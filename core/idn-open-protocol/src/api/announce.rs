//! Where a publisher's outputs are announced on the local network: with mDNS, on or off while
//! they run, and on the listing port.

use super::*;
use crate::discovery::ListAddress;

/// How long the thread that follows the site's list waits at most before it looks whether
/// its publisher is still there.
const LOOK: std::time::Duration = std::time::Duration::from_secs(1);

/// The announcements of one publisher.
pub(super) struct Announced {
    /// What is announced now: the listing port's document, and what mDNS starts with.
    sources: Arc<Mutex<Vec<Published>>>,
    /// The listing port, served whether mDNS is on or off: one owner for good, so that a
    /// change never leaves the port closed.
    _listing: Option<Listing>,
    /// mDNS while it is on. Held through each change, so that announcements and goodbyes go
    /// out in the order asked for.
    responder: Mutex<Option<Responder>>,
}

impl Announced {
    /// Nothing announced yet; `listing`: with the listing port, `mdns`: with mDNS.
    pub(super) fn start(host: &HostInfo, listing: bool, mdns: bool) -> io::Result<Announced> {
        let responder = mdns
            .then(|| Responder::start(host.clone(), Vec::new(), false))
            .transpose()?;
        let sources: Arc<Mutex<Vec<Published>>> = Arc::default();
        Ok(Announced {
            _listing: listing.then(|| Listing::start(host.listing_port, sources.clone())),
            sources,
            responder: Mutex::new(responder),
        })
    }

    /// Announces `s`, in place of a source of the same name.
    pub(super) fn add(&self, s: &Published) {
        let responder = self.responder.lock_ok();
        {
            let mut all = self.sources.lock_ok();
            all.retain(|x| x.name != s.name);
            all.push(s.clone());
        }
        if let Some(r) = &*responder {
            r.add(s.clone());
        }
    }

    /// Announces `s` no more.
    pub(super) fn remove(&self, s: &Published) {
        let responder = self.responder.lock_ok();
        self.sources
            .lock_ok()
            .retain(|x| !(x.name == s.name && x.port == s.port));
        if let Some(r) = &*responder {
            r.remove(&s.name, s.port);
        }
    }

    /// Turns mDNS on, with what is announced now, or off, with goodbyes for it. Nothing
    /// happens when it is so already.
    pub(super) fn set_mdns(&self, host: &HostInfo, on: bool) -> io::Result<()> {
        let mut responder = self.responder.lock_ok();
        if responder.is_some() == on {
            return Ok(());
        }
        *responder = if on {
            // (The machine may be on another network than when the publisher was made.)
            let now = host
                .all_interfaces
                .then(|| HostInfo::local(None).ok())
                .flatten();
            let host = HostInfo {
                listing_port: host.listing_port,
                ..now.unwrap_or_else(|| host.clone())
            };
            let sources = self.sources.lock_ok().clone();
            Some(Responder::start(host, sources, false)?)
        } else {
            None
        };
        Ok(())
    }
}

/// Turns the mDNS of `publisher` on while the IDN Node has no list for the machine, and off
/// while it has one, until the publisher is gone. Its outputs go on as they are.
pub(super) fn follow_list(publisher: Weak<PublisherInner>, list: Arc<ListAddress>) {
    let mut said = false;
    loop {
        let (now, seen) = list.get();
        {
            let Some(p) = publisher.upgrade() else { return };
            match p.announced.set_mdns(&p.host, now.is_none()) {
                Ok(()) => said = false,
                // (Tried again at each look.)
                Err(e) if !said => {
                    said = true;
                    crate::log::log(&format!("mDNS can't be started: {e}; tried again"));
                }
                Err(_) => {}
            }
        }
        list.wait(seen, LOOK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::query_listing;
    use std::time::Duration;

    /// The listing port lists the sources of now while mDNS goes on and off, and mDNS starts
    /// with them.
    #[test]
    fn the_listing_port_stays_through_a_change_of_mdns() {
        let Ok(mut host) = HostInfo::local(None) else {
            idn_common::testing::skip("network", "no multicast interface here");
            return;
        };
        let free = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        host.listing_port = free.local_addr().unwrap().port();
        drop(free);
        let port = host.listing_port;
        let a = Announced::start(&host, true, false).unwrap();
        let source = |name: &str, port| Published {
            name: format!("LISTED{} ({name})", std::process::id()),
            port,
            groups: vec!["public".into()],
            routing: false,
            idn_ext: None,
        };
        let listed = || {
            let at = SocketAddr::from(([127, 0, 0, 1], port));
            let all = query_listing(at, Duration::from_secs(5)).unwrap();
            all.iter().map(|s| s.port).collect::<Vec<_>>()
        };
        a.add(&source("One", 15_981));
        assert_eq!(listed(), [15_981]);
        a.set_mdns(&host, true).unwrap();
        a.set_mdns(&host, true).unwrap();
        assert!(a.responder.lock_ok().is_some());
        assert_eq!(listed(), [15_981]);
        a.add(&source("Two", 15_982));
        a.remove(&source("One", 15_981));
        assert_eq!(listed(), [15_982]);
        a.set_mdns(&host, false).unwrap();
        assert!(a.responder.lock_ok().is_none());
        assert_eq!(listed(), [15_982]);
    }
}
