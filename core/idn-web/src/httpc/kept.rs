//! Connections kept open between the requests of one caller ([`Kept`]).

use super::wire::{Keep, Link, is_quiet};
use idn_common::sync::LockOk as _;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How long a connection nobody uses is kept.
const IDLE: Duration = Duration::from_secs(30);

/// The most connections kept to one host.
const MOST: usize = 4;

/// Connections kept open for the next request to the same host under the same TLS settings
/// ([`super::Ask::kept`]): up to 4 to a host, each for 30 s after its last answer at most, and
/// none past the last clone of this. A request for which asking twice could do something twice
/// (any but `GET`, `HEAD`, `PUT` and `DELETE`) never goes over one: a server may end it just as
/// the request goes, and whether the request was taken can't be told then. Those four are
/// sent once more, over a new connection, when a kept one fails before a byte of the answer.
#[derive(Clone, Default)]
pub struct Kept(Arc<Mutex<Shelf>>);

#[derive(Default)]
struct Shelf {
    /// In the order they were put here.
    idle: Vec<Idle>,
    /// Held while a thread closes what is idle too long; gone with the shelf, which ends that
    /// thread at once.
    sweeper: Option<Sender<()>>,
}

struct Idle {
    to: Door,
    link: Link<'static>,
    since: Instant,
}

/// Where a connection goes.
#[derive(Clone)]
pub(super) struct Door {
    /// Under TLS, and with which settings when not the usual ones.
    pub secure: bool,
    pub tls: Option<Arc<rustls::ClientConfig>>,
    pub host: String,
    pub port: u16,
}

impl Door {
    fn is(&self, other: &Door) -> bool {
        let same_tls = match (&self.tls, &other.tls) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        same_tls
            && self.secure == other.secure
            && self.port == other.port
            && self.host == other.host
    }
}

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Kept({})", self.0.lock_ok().idle.len())
    }
}

impl Kept {
    /// A connection to `to` that is still open, the last one used first; its reads and writes
    /// wait up to `timeout`.
    pub(super) fn take(&self, to: &Door, timeout: Duration) -> Option<Link<'static>> {
        let mut shelf = self.0.lock_ok();
        while let Some(n) = shelf.idle.iter().rposition(|i| i.to.is(to)) {
            let i = shelf.idle.remove(n);
            if i.since.elapsed() < IDLE && is_quiet(&i.link, timeout) {
                return Some(i.link);
            }
        }
        None
    }

    /// What puts a connection to `to` here once its answer was read.
    pub(super) fn keep(&self, to: Door) -> Keep<'static> {
        let kept = self.clone();
        Box::new(move |link| kept.put(to, link))
    }

    fn put(&self, to: Door, link: Link<'static>) {
        let mut shelf = self.0.lock_ok();
        if shelf.sweeper.is_none() {
            let (held, gone) = channel();
            let of = Arc::downgrade(&self.0);
            let sweeper = std::thread::Builder::new()
                .name("http-kept".into())
                .spawn(move || sweep(&of, &gone));
            // (Nothing would close it: not kept.)
            if sweeper.is_err() {
                return;
            }
            shelf.sweeper = Some(held);
        }
        if shelf.idle.iter().filter(|i| i.to.is(&to)).count() >= MOST
            && let Some(oldest) = shelf.idle.iter().position(|i| i.to.is(&to))
        {
            shelf.idle.remove(oldest);
        }
        shelf.idle.push(Idle {
            to,
            link,
            since: Instant::now(),
        });
    }
}

/// Closes the connections of `shelf` idle too long, until none is left or the shelf is gone.
fn sweep(shelf: &Weak<Mutex<Shelf>>, gone: &Receiver<()>) {
    let mut wait = IDLE;
    while gone.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
        let Some(shelf) = shelf.upgrade() else {
            return;
        };
        let mut shelf = shelf.lock_ok();
        shelf.idle.retain(|i| i.since.elapsed() < IDLE);
        let Some(longest) = shelf.idle.iter().map(|i| i.since.elapsed()).max() else {
            shelf.sweeper = None;
            return;
        };
        wait = IDLE.saturating_sub(longest).max(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire::{Conn, Patient};
    use super::*;
    use std::net::{TcpListener, TcpStream};

    const WAIT: Duration = Duration::from_secs(5);

    /// A connection on this machine, and its other end.
    fn pair(l: &TcpListener) -> (Link<'static>, TcpStream) {
        let inner = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let link = Link::new(Conn::Plain(Patient {
            inner,
            stop: None,
            timeout: WAIT,
            heard: Instant::now(),
            until: None,
        }));
        (link, l.accept().unwrap().0)
    }

    fn door(host: &str) -> Door {
        Door {
            secure: false,
            tls: None,
            host: host.into(),
            port: 80,
        }
    }

    #[test]
    fn a_connection_is_kept_for_its_host_while_it_is_open_and_not_for_long() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let kept = Kept::default();
        let (a, _a) = pair(&l);
        kept.put(door("a"), a);
        assert!(kept.take(&door("b"), WAIT).is_none());
        let mut secure = door("a");
        secure.secure = true;
        assert!(kept.take(&secure, WAIT).is_none());
        let a = kept.take(&door("a"), WAIT).expect("kept");
        assert!(
            kept.take(&door("a"), WAIT).is_none(),
            "used by one at a time"
        );
        // Too long unused.
        kept.put(door("a"), a);
        if let Some(before) = Instant::now().checked_sub(IDLE) {
            kept.0.lock_ok().idle[0].since = before;
            assert!(kept.take(&door("a"), WAIT).is_none());
        }
        // Ended by the server, or something said unasked.
        let (b, end) = pair(&l);
        kept.put(door("b"), b);
        drop(end);
        std::thread::sleep(Duration::from_millis(100));
        assert!(kept.take(&door("b"), WAIT).is_none());
        let (c, mut end) = pair(&l);
        kept.put(door("c"), c);
        std::io::Write::write_all(&mut end, b"x").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(kept.take(&door("c"), WAIT).is_none());
    }

    #[test]
    fn a_few_are_kept_to_a_host_and_none_past_their_owner() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let kept = Kept::default();
        let mut ends = Vec::new();
        for _ in 0..MOST + 2 {
            let (link, end) = pair(&l);
            kept.put(door("a"), link);
            ends.push(end);
        }
        assert_eq!(kept.0.lock_ok().idle.len(), MOST);
        drop(kept);
        for mut end in ends {
            end.set_read_timeout(Some(WAIT)).unwrap();
            let closed = std::io::Read::read(&mut end, &mut [0u8; 1]);
            assert_eq!(closed.unwrap(), 0);
        }
    }
}
