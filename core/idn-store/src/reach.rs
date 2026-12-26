//! Whether the database's server is there at all, told apart from a statement that is only
//! slow.
//!
//! A server that dropped off the network says nothing, and one that is frozen doesn't
//! either while its system still acknowledges what is sent: seen from a connection, both
//! look like a statement that takes long. So a call that has waited a while
//! ([`Reach::wonder`]) has the server asked, on a connection of its own, the one question
//! every Postgres (and every pooler) answers at once and before any sign-in: whether it
//! speaks TLS. One answer, whatever it says, and the statement is slow: it is waited for.
//! None, twice in a row, and the server is gone: every call waiting fails, those after it fail at once, and
//! the server is asked again and again until it answers.
//!
//! The asking is done on a thread of its own, so no call ever waits for it.

use super::PgConfig;
use super::pgtls;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use postgres::config::Host;
use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How long the server has for its answer, over all of its addresses.
const ASK_WAIT: Duration = Duration::from_secs(3);

/// The least one address of several has.
const ASK_WAIT_LEAST: Duration = Duration::from_secs(1);

/// While the server is away, the wait before it is asked again: the first and the longest.
const AGAIN_FIRST: Duration = Duration::from_millis(250);
const AGAIN_MOST: Duration = Duration::from_secs(1);

/// Postgres's SSLRequest: its length (8), then its code (1234, 5679). Answered with one
/// byte.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

/// One place the server may be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Socket(std::path::PathBuf),
}

/// Where the server of `c` is now (its names looked up, which may take a while): every
/// address of every host.
pub(crate) fn places(c: &postgres::Config) -> Vec<Place> {
    let ports = c.get_ports();
    // One port for all the hosts, or one each.
    let port = |i: usize| ports.get(i).or(ports.first()).copied().unwrap_or(5432);
    let addrs = c.get_hostaddrs();
    if !addrs.is_empty() {
        // (Given beside the names, the addresses are what is connected to.)
        return addrs
            .iter()
            .enumerate()
            .map(|(i, a)| Place::Tcp(SocketAddr::new(*a, port(i))))
            .collect();
    }
    let mut out = Vec::new();
    for (i, h) in c.get_hosts().iter().enumerate() {
        match h {
            Host::Tcp(name) => {
                if let Ok(found) = (name.as_str(), port(i)).to_socket_addrs() {
                    out.extend(found.map(Place::Tcp));
                }
            }
            #[cfg(unix)]
            Host::Unix(dir) => {
                out.push(Place::Socket(dir.join(format!(".s.PGSQL.{}", port(i)))));
            }
        }
    }
    out
}

/// The question on `s`: any byte back is an answer.
fn asked(mut s: impl io::Read + io::Write) -> io::Result<()> {
    s.write_all(&SSL_REQUEST)?;
    let mut one = [0u8; 1];
    match s.read(&mut one)? {
        // (What stands in front of a server that is gone may take a connection and close
        // it.)
        0 => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection was closed unanswered",
        )),
        _ => Ok(()),
    }
}

fn ask_one(p: &Place, wait: Duration) -> io::Result<()> {
    match p {
        Place::Tcp(a) => {
            let s = TcpStream::connect_timeout(a, wait)?;
            s.set_read_timeout(Some(wait))?;
            s.set_write_timeout(Some(wait))?;
            asked(s)
        }
        #[cfg(unix)]
        Place::Socket(path) => {
            let s = std::os::unix::net::UnixStream::connect(path)?;
            s.set_read_timeout(Some(wait))?;
            s.set_write_timeout(Some(wait))?;
            asked(s)
        }
    }
}

/// Whether `e` says that the server didn't answer, not that it couldn't be asked (no file
/// left to open a connection with).
fn says_away(e: &io::Error) -> bool {
    use io::ErrorKind as K;
    matches!(
        e.kind(),
        K::TimedOut
            | K::WouldBlock
            | K::ConnectionRefused
            | K::ConnectionReset
            | K::ConnectionAborted
            | K::NotConnected
            | K::BrokenPipe
            | K::UnexpectedEof
            | K::HostUnreachable
            | K::NetworkUnreachable
            | K::NotFound
    )
}

/// The places asked in turn, `wait` between them; `Err`: none answered, with why.
/// Answered too when one couldn't be asked: nothing is known against it.
fn ask(places: &[Place], wait: Duration) -> Result<(), String> {
    let each = (wait / places.len().max(1) as u32).max(ASK_WAIT_LEAST.min(wait));
    let mut why = None;
    for p in places {
        match ask_one(p, each) {
            Ok(()) => return Ok(()),
            Err(e) if !says_away(&e) => return Ok(()),
            Err(e) => {
                let e = match e.kind() {
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                        "no answer in time".to_owned()
                    }
                    _ => e.to_string(),
                };
                why.get_or_insert(e);
            }
        }
    }
    why.map_or(Ok(()), Err)
}

/// What is known of the server.
#[derive(Default)]
struct State {
    /// Since when it gives no answer (ms since 1970); `None` while it does.
    away_since_ms: Option<i64>,
    /// Why, the last time.
    why: String,
    /// Goes up when it goes and when it is back.
    changes: u64,
    /// When it last did.
    changed: Option<Instant>,
    /// It is being asked now, or again and again while it is away.
    asking: bool,
    /// When it last answered the question.
    answered: Option<Instant>,
    /// Where it was when a connection was last made.
    places: Vec<Place>,
}

/// Whether a store's server is there: shared by the store's connections.
pub(crate) struct Reach {
    cfg: Arc<PgConfig>,
    /// How long a call waits before the server is asked; `None`: it never is.
    after: Option<Duration>,
    /// How long the server has for its answer.
    wait: Duration,
    state: Mutex<State>,
}

impl Reach {
    pub(crate) fn new(cfg: Arc<PgConfig>, after: Option<Duration>) -> Arc<Reach> {
        Reach::waiting(cfg, after, ASK_WAIT)
    }

    /// [`new`](Self::new), the server having `wait` for its answer.
    pub(crate) fn waiting(
        cfg: Arc<PgConfig>,
        after: Option<Duration>,
        wait: Duration,
    ) -> Arc<Reach> {
        Arc::new(Reach {
            cfg,
            after,
            wait,
            state: Mutex::default(),
        })
    }

    /// Before a call: the number its wait is held against ([`changes`](Self::changes)), or
    /// the error it ends with at once while the server is away.
    pub(crate) fn begin(&self) -> io::Result<u64> {
        let s = self.state.lock_ok();
        match s.away_since_ms {
            Some(_) => Err(away(&s.why)),
            None => Ok(s.changes),
        }
    }

    /// Goes up when the server goes and when it is back: a connection or a call from before
    /// is not to be waited for.
    pub(crate) fn changes(&self) -> u64 {
        self.state.lock_ok().changes
    }

    /// Whether the server went or came back at `t` or later, as this store saw it.
    pub(crate) fn changed_since(&self, t: Instant) -> bool {
        self.state.lock_ok().changed.is_some_and(|c| c >= t)
    }

    /// The error of a call cut off as the server went (it may be back already).
    pub(crate) fn error(&self) -> io::Error {
        away(&self.state.lock_ok().why)
    }

    /// Since when the server gives no answer (ms since 1970); `None` while it does, as far
    /// as is known.
    pub(crate) fn away_since_ms(&self) -> Option<i64> {
        self.state.lock_ok().away_since_ms
    }

    /// Where the server is, as a connection to it is being made.
    pub(crate) fn at(&self, places: Vec<Place>) {
        if !places.is_empty() {
            self.state.lock_ok().places = places;
        }
    }

    /// A call has waited for `waited`: the server is asked whether it is there, unless it
    /// has answered that just now.
    pub(crate) fn wonder(self: &Arc<Self>, waited: Duration) {
        let Some(after) = self.after else {
            return;
        };
        let lately = || {
            let at = self.state.lock_ok().answered;
            at.is_some_and(|t| t.elapsed() < after)
        };
        if waited >= after && !lately() {
            self.doubt();
        }
    }

    /// A connection was lost or couldn't be made: the server is asked whether it is there
    /// (nothing when it is being asked).
    pub(crate) fn doubt(self: &Arc<Self>) {
        if self.after.is_none() || std::mem::replace(&mut self.state.lock_ok().asking, true) {
            return;
        }
        // Held weakly: the thread ends with the store.
        let me = Arc::downgrade(self);
        let made = std::thread::Builder::new()
            .name("idn-store-pg-ask".into())
            .spawn(move || watch(&me));
        if made.is_err() {
            self.state.lock_ok().asking = false;
        }
    }

    /// The server answered. Back after being away, that is in the log.
    fn there(&self) {
        let away = {
            let mut s = self.state.lock_ok();
            s.asking = false;
            s.answered = Some(Instant::now());
            let away = s.away_since_ms.take();
            if away.is_some() {
                s.changes += 1;
                s.changed = Some(Instant::now());
            }
            away
        };
        if let Some(since) = away {
            self.cfg.log(&format!(
                "store: the database (schema {:?}) answers again after {} s",
                self.cfg.schema(),
                now_ms().saturating_sub(since).max(0) / 1000
            ));
        }
    }

    /// The server didn't answer.
    fn gone(&self, why: String) {
        self.cfg.log(&format!(
            "store: the database (schema {:?}) doesn't answer ({why}): calls to it fail at \
             once until it does",
            self.cfg.schema()
        ));
        let mut s = self.state.lock_ok();
        s.away_since_ms = Some(now_ms());
        s.why = why;
        s.changes += 1;
        s.changed = Some(Instant::now());
    }

    /// Where the server is by its config now (its names looked up).
    fn look_up(&self) -> Vec<Place> {
        pgtls::settings_with(&self.cfg.url, None)
            .ok()
            .and_then(|s| s.url.parse::<postgres::Config>().ok())
            .map(|c| places(&c))
            .unwrap_or_default()
    }
}

/// A call's error while the server is away.
fn away(why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        format!("database: the server doesn't answer ({why})"),
    )
}

fn now_ms() -> i64 {
    i64::try_from(idn_common::epoch::millis()).unwrap_or(i64::MAX)
}

/// Asks the server once; when it doesn't answer says so, and asks on until it does or the
/// store is gone.
fn watch(reach: &Weak<Reach>) {
    // Where it was when connected to: its name is not looked up first, which may take long
    // on a network that is gone.
    let Some((known, wait)) = reach.upgrade().map(|r| {
        let known = r.state.lock_ok().places.clone();
        let known = if known.is_empty() { r.look_up() } else { known };
        (known, r.wait)
    }) else {
        return;
    };
    // Asked twice before it counts as gone: a server too busy to answer a new connection
    // once is there, and calling it gone fails every call and drops every connection.
    let first = ask(&known, wait).or_else(|_| ask(&known, wait));
    let Some(r) = reach.upgrade() else {
        return;
    };
    match first {
        Ok(()) => return r.there(),
        Err(why) => r.gone(why),
    }
    drop(r);
    let mut again = Backoff::new(AGAIN_FIRST, AGAIN_MOST);
    loop {
        std::thread::sleep(again.next());
        // Its name looked up each time: it may come back at another address.
        let Some(now) = reach.upgrade().map(|r| r.look_up()) else {
            return;
        };
        let now = if now.is_empty() { &known } else { &now };
        if ask(now, wait).is_ok() {
            if let Some(r) = reach.upgrade() {
                r.there();
            }
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A server that takes every connection, and answers the question only while told to.
    pub(crate) struct Fake {
        pub(crate) port: u16,
        pub(crate) answers: Arc<AtomicBool>,
    }

    impl Fake {
        pub(crate) fn start(answers: bool) -> Fake {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            let answers = Arc::new(AtomicBool::new(answers));
            let on = answers.clone();
            std::thread::spawn(move || {
                // (Kept open: a frozen server closes nothing.)
                let mut held = Vec::new();
                for s in l.incoming() {
                    let Ok(mut s) = s else { return };
                    if on.load(Ordering::SeqCst) {
                        let mut b = [0u8; 8];
                        if s.read_exact(&mut b).is_ok() && b == SSL_REQUEST {
                            let _ = s.write_all(b"N");
                        }
                    }
                    held.push(s);
                }
            });
            Fake { port, answers }
        }

        pub(crate) fn place(&self) -> Place {
            Place::Tcp(SocketAddr::from(([127, 0, 0, 1], self.port)))
        }

        pub(crate) fn config(&self) -> Arc<PgConfig> {
            let url = format!("postgres://u:secret@127.0.0.1:{}/x", self.port);
            Arc::new(PgConfig::new(&url, "idn").unwrap())
        }
    }

    /// Waits until `f` holds, 20 s at most.
    pub(crate) fn until(what: &str, f: impl Fn() -> bool) {
        let began = Instant::now();
        while !f() {
            assert!(began.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    const SHORT: Duration = Duration::from_millis(200);

    #[test]
    fn a_server_that_answers_is_there_and_one_that_is_silent_or_gone_is_not() {
        let good = Fake::start(true);
        assert_eq!(ask(&[good.place()], Duration::from_secs(10)), Ok(()));
        let silent = Fake::start(false);
        assert_eq!(
            ask(&[silent.place()], SHORT),
            Err("no answer in time".to_owned())
        );
        // One of several is enough.
        assert_eq!(
            ask(&[silent.place(), good.place()], Duration::from_secs(4)),
            Ok(())
        );
        // (A port just let go of: nothing listens there.)
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let none = Place::Tcp(SocketAddr::from(([127, 0, 0, 1], port)));
        assert!(ask(&[none], Duration::from_secs(4)).is_err());
        // Nowhere to ask: nothing is known against it.
        assert_eq!(ask(&[], SHORT), Ok(()));
    }

    #[test]
    fn a_connection_closed_unanswered_is_no_answer() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = Place::Tcp(l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0u8; 8];
            let _ = s.read_exact(&mut b);
        });
        assert!(ask(&[at], Duration::from_secs(10)).is_err());
    }

    #[test]
    fn being_unable_to_ask_says_nothing_of_the_server() {
        assert!(says_away(&io::ErrorKind::ConnectionRefused.into()));
        assert!(says_away(&io::ErrorKind::TimedOut.into()));
        assert!(!says_away(&io::Error::other("too many open files")));
    }

    #[test]
    fn every_address_of_the_config_is_a_place() {
        let c: postgres::Config = "host=127.0.0.1,127.0.0.2 port=6000,6001 user=u"
            .parse()
            .unwrap();
        let at = |ip: [u8; 4], port| Place::Tcp(SocketAddr::from((ip, port)));
        assert_eq!(
            places(&c),
            [at([127, 0, 0, 1], 6000), at([127, 0, 0, 2], 6001)]
        );
        // Without a port, Postgres's own; an address given beside the name is the place.
        let c: postgres::Config = "host=db.invalid hostaddr=127.0.0.3 user=u".parse().unwrap();
        assert_eq!(places(&c), [at([127, 0, 0, 3], 5432)]);
    }

    /// Away, then back: calls are refused meanwhile with one error, which names no address
    /// and no password, and the server is asked on without any call.
    #[test]
    fn a_server_that_goes_is_away_until_it_answers() {
        let s = Fake::start(false);
        let r = Reach::waiting(s.config(), Some(SHORT), SHORT);
        r.at(vec![s.place()]);
        let at_first = r.begin().unwrap();
        let began = Instant::now();
        assert!(!r.changed_since(began));
        // Not asked before a call has waited long enough.
        r.wonder(SHORT / 2);
        assert!(!r.state.lock_ok().asking);
        r.wonder(SHORT);
        until("found away", || r.away_since_ms().is_some());
        let e = r.begin().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(e.to_string(), r.error().to_string());
        assert!(!e.to_string().contains("secret") && !e.to_string().contains("127.0.0.1"));
        assert_ne!(r.changes(), at_first);
        assert!(r.changed_since(began) && !r.changed_since(Instant::now()));
        s.answers.store(true, Ordering::SeqCst);
        until("found back", || r.away_since_ms().is_none());
        assert!(r.begin().unwrap() > at_first + 1);
        // Answered just now: not asked again.
        r.state.lock_ok().answered = Some(Instant::now() + Duration::from_secs(60));
        r.wonder(SHORT);
        assert!(!r.state.lock_ok().asking);
    }

    #[test]
    fn a_server_is_never_asked_when_that_is_off() {
        let s = Fake::start(false);
        let r = Reach::waiting(s.config(), None, SHORT);
        r.at(vec![s.place()]);
        r.wonder(Duration::from_secs(3600));
        r.doubt();
        assert!(!r.state.lock_ok().asking);
    }
}
