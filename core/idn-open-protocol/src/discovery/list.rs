//! The site's source list (a Discovery Server) a program uses: an address of its own, or the
//! one of the machine's IDN Node, which may change while the program runs.

use super::ds;
use crate::secure::SecureConfig;
use idn_common::sync::{LockOk as _, Version};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The address of the site's list as the IDN Node says it, now: `None` while the machine has
/// none (sources are then found and announced with mDNS). It outlives the connection to the
/// Node: with the Node gone, the last one said stays.
#[derive(Debug, Default)]
pub struct ListAddress {
    address: Mutex<Option<String>>,
    /// Goes up with each change of `address`, while it is held.
    changes: Version,
}

impl ListAddress {
    /// `address` (`host` or `host:port`; empty: none).
    pub fn new(address: Option<&str>) -> ListAddress {
        ListAddress {
            address: Mutex::new(given(address)),
            changes: Version::new(),
        }
    }

    /// The address, and how often it changed so far.
    pub fn get(&self) -> (Option<String>, u64) {
        let a = self.address.lock_ok();
        (a.clone(), self.changes.current())
    }

    /// Sets the address (empty: none) and wakes who waits for a change; whether it is another
    /// one than before.
    pub fn set(&self, address: Option<&str>) -> bool {
        let new = given(address);
        let mut a = self.address.lock_ok();
        if *a == new {
            return false;
        }
        *a = new;
        self.changes.bump();
        true
    }

    /// Waits up to `timeout` for a change after the first `seen`, and gives what
    /// [`get`](Self::get) does then.
    pub fn wait(&self, seen: u64, timeout: Duration) -> (Option<String>, u64) {
        self.changes.wait_past(seen, timeout);
        self.get()
    }
}

/// An address that says something.
fn given(address: Option<&str>) -> Option<String> {
    address
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
}

/// Which list a program signs its sources up at and looks sources up in.
#[derive(Debug, Clone, Default)]
pub enum ListServer {
    /// None: mDNS.
    #[default]
    None,
    /// The program's own setting: it stays, whatever the machine's IDN Node says.
    Fixed(SocketAddr),
    /// The IDN Node's, followed as it changes, comes and goes.
    Node(Arc<ListAddress>),
}

impl ListServer {
    /// `own`, the program's own setting, if there is one; else the IDN Node's, when `secure`
    /// has the machine's membership from it; else none. Fails when `own` can't be looked up.
    pub fn of(own: Option<&str>, secure: Option<&SecureConfig>) -> io::Result<ListServer> {
        Ok(match (own, node_address(secure)) {
            (Some(own), _) => ListServer::Fixed(ds::server_addr(own)?),
            (None, Some(node)) => ListServer::Node(node),
            (None, None) => ListServer::None,
        })
    }

    /// Whether there is no list now.
    pub fn is_none(&self) -> bool {
        match self {
            ListServer::None => true,
            ListServer::Fixed(_) => false,
            ListServer::Node(a) => a.get().0.is_none(),
        }
    }
}

impl From<SocketAddr> for ListServer {
    fn from(a: SocketAddr) -> ListServer {
        ListServer::Fixed(a)
    }
}

/// How often a thread that waits looks whether it is to stop.
const LOOK: Duration = Duration::from_millis(100);

/// The list as a background thread uses it: where it is now, and whether it is elsewhere
/// since the thread last asked.
pub(crate) struct Follow {
    list: ListServer,
    /// The Node's address as last asked for, and how often it had changed.
    now: Option<String>,
    seen: u64,
    /// What `now` was last looked up as: used while its name can't be looked up.
    known: Option<(String, SocketAddr)>,
}

impl Follow {
    pub(crate) fn new(list: ListServer) -> Follow {
        Follow {
            list,
            now: None,
            seen: 0,
            known: None,
        }
    }

    /// Whether there is a list now, taken as known from here on ([`moved`](Self::moved)).
    pub(crate) fn there(&mut self) -> bool {
        match &self.list {
            ListServer::None => false,
            ListServer::Fixed(_) => true,
            ListServer::Node(a) => {
                (self.now, self.seen) = a.get();
                self.now.is_some()
            }
        }
    }

    /// Where the list is, as [`there`](Self::there) last found it; a name is looked up (which
    /// may take seconds). `None`: there is none, or its name can't be looked up now.
    pub(crate) fn server(&mut self) -> Option<SocketAddr> {
        if let ListServer::Fixed(a) = &self.list {
            return Some(*a);
        }
        let name = self.now.as_ref()?;
        match ds::server_addr(name) {
            Ok(a) => {
                self.known = Some((name.clone(), a));
                Some(a)
            }
            Err(_) => self
                .known
                .as_ref()
                .filter(|(n, _)| n == name)
                .map(|(_, a)| *a),
        }
    }

    /// Whether the list is elsewhere, there again or gone since [`there`](Self::there) was
    /// asked.
    pub(crate) fn moved(&self) -> bool {
        match &self.list {
            ListServer::Node(a) => a.changes.current() != self.seen && a.get().0 != self.now,
            _ => false,
        }
    }

    /// Waits up to `d`, less once the list [`moved`](Self::moved) or `stop` is set; whether
    /// `stop` is.
    pub(crate) fn wait(&mut self, stop: &AtomicBool, d: Duration) -> bool {
        let ListServer::Node(a) = &self.list else {
            return ds::sleep_or_stop(stop, d);
        };
        let end = Instant::now() + d;
        while !stop.load(Ordering::Relaxed) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let (now, n) = a.wait(self.seen, left.min(LOOK));
            if now != self.now {
                return false;
            }
            self.seen = n;
        }
        true
    }
}

/// Whether the site's list answers, as a connection kept open to it finds. Not known
/// (`None`) until that connection has been made once: a list that doesn't take it at all
/// isn't one that went away.
#[derive(Debug, Default)]
pub(crate) struct Answers(AtomicU8);

impl Answers {
    pub(crate) fn get(&self) -> Option<bool> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n == 1),
        }
    }

    pub(crate) fn set(&self, answers: Option<bool>) {
        let n = match answers {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        self.0.store(n, Ordering::Relaxed);
    }
}

/// The IDN Node's address of the list, when `secure` has the machine's membership from it.
pub(crate) fn node_address(secure: Option<&SecureConfig>) -> Option<Arc<ListAddress>> {
    secure?.site.as_ref()?.node_list()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_counted_and_wakes_who_waits() {
        let a = Arc::new(ListAddress::new(Some("")));
        assert_eq!(a.get(), (None, 0));
        assert!(!a.set(None) && !a.set(Some(" ")), "still none");
        let waiter = {
            let a = a.clone();
            std::thread::spawn(move || a.wait(0, Duration::from_secs(20)))
        };
        assert!(a.set(Some("10.0.0.5")));
        assert_eq!(waiter.join().unwrap(), (Some("10.0.0.5".into()), 1));
        assert!(!a.set(Some("10.0.0.5")), "the same one");
        assert_eq!(a.wait(1, Duration::from_millis(10)).1, 1);
        assert!(a.set(None));
        assert_eq!(a.get(), (None, 2));
    }

    #[test]
    fn a_thread_that_follows_sees_each_move_once() {
        let node = Arc::new(ListAddress::new(Some("127.0.0.1:5001")));
        let mut f = Follow::new(ListServer::Node(node.clone()));
        let stop = AtomicBool::new(false);
        assert!(f.there() && !f.moved());
        assert_eq!(f.server(), Some("127.0.0.1:5001".parse().unwrap()));
        // There and back between two looks: nothing to do.
        node.set(None);
        node.set(Some("127.0.0.1:5001"));
        assert!(!f.moved());
        node.set(None);
        assert!(f.moved());
        let t = Instant::now();
        assert!(!f.wait(&stop, Duration::from_secs(30)));
        assert!(t.elapsed() < Duration::from_secs(10), "no wait for a move");
        assert!(!f.there() && !f.moved());
        assert_eq!(f.server(), None);
        stop.store(true, Ordering::Relaxed);
        assert!(f.wait(&stop, Duration::from_secs(30)));
    }

    #[test]
    fn a_programs_own_list_is_fixed() {
        let own = ListServer::of(Some("127.0.0.1"), None).unwrap();
        assert!(matches!(own, ListServer::Fixed(a) if a.port() == ds::DEFAULT_PORT));
        assert!(!own.is_none());
        assert!(ListServer::of(None, None).unwrap().is_none());
        let node = Arc::new(ListAddress::new(None));
        let followed = ListServer::Node(node.clone());
        assert!(followed.is_none());
        node.set(Some("127.0.0.1"));
        assert!(!followed.is_none());
    }
}
