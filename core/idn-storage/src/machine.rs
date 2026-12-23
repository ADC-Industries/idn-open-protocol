//! How many transfers the other programs of this machine have under way ([`Machine`]), so
//! that a location's speed is shared by all that use it ([`crate::Speed`]): a Site Manager's
//! backup, a Node's backup, a check of the copies, each in a program of its own, together
//! stay within its limit. They are counted for each location by itself, by its id: one to
//! another location takes nothing from this one.
//!
//! The programs meet on a loopback TCP port ([`idn_common::ports::CLOUD_SPEED`]): the
//! first to need it listens, the others connect to it. Each says how many transfers it
//! has under way to each location (a line `ID=N ID=N …`, empty for none, when that changes
//! and every [`EVERY`]); the one listening answers each with the machine's totals (a line of
//! the same form). One that falls silent for
//! [`SILENT`] counts for nothing; when the listener ends, another takes its place. A
//! program alone, or one that can't use the port, shares with nobody: its own limit, as
//! before.

use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// How often a count is said again while nothing changes.
const EVERY: Duration = Duration::from_secs(2);
/// A program not heard for this long counts for nothing.
const SILENT: Duration = Duration::from_secs(6);
/// One look at the sockets.
const TICK: Duration = Duration::from_millis(100);
/// The most transfers to one location a program is counted for, the most locations in a
/// line, and the most programs heard.
const MOST: usize = 64;
const LOCATIONS: usize = 32;
const PROGRAMS: usize = 32;
/// The longest a line can be (an id has 64 characters at most), and what is read ahead.
const LINE_MOST: usize = 8192;

/// Transfers under way by the id of the location they go to (none: not in it).
type Counts = BTreeMap<String, usize>;

/// `counts` as a line says them.
fn line(counts: &Counts) -> String {
    let each: Vec<String> = counts
        .iter()
        .take(LOCATIONS)
        .map(|(id, n)| format!("{id}={n}"))
        .collect();
    each.join(" ") + "\n"
}

/// What a line says; `None`: it is none of ours.
fn read_line(line: &[u8]) -> Option<Counts> {
    std::str::from_utf8(line)
        .ok()?
        .split_whitespace()
        .map(|one| {
            let (id, n) = one.split_once('=')?;
            Some((id.to_owned(), n.parse::<usize>().ok()?))
        })
        .collect()
}

/// One counter's transfers under way.
struct Mine {
    id: u64,
    location: String,
    n: usize,
}

/// Who is told of a change: the counter, its location, and how.
struct Tell {
    id: u64,
    location: String,
    changed: Arc<dyn Fn() + Send + Sync>,
}

/// What is told when the others' count changes.
type Changed = Box<dyn Fn() + Send + Sync>;

/// The transfers under way on this machine, in this program and the others.
pub struct Machine {
    port: u16,
    /// This program's, by who counts them ([`Machine::count`]).
    mine: Mutex<Vec<Mine>>,
    next: AtomicU64,
    /// The other programs', as last heard.
    others: Mutex<Counts>,
    started: AtomicBool,
    told: Mutex<Vec<Tell>>,
}

/// One counting its transfers into a [`Machine`]; dropped, they count no more.
pub struct Counted {
    machine: Arc<Machine>,
    id: u64,
    location: String,
}

impl Machine {
    /// This machine's, on IDN's port; `None` in this crate's tests and with
    /// `IDN_CLOUD_SPEED_SHARE=off` (each program its own limit).
    pub fn this() -> Option<Arc<Machine>> {
        static THIS: OnceLock<Arc<Machine>> = OnceLock::new();
        if cfg!(test) || idn_common::switches::off("IDN_CLOUD_SPEED_SHARE") {
            return None;
        }
        Some(
            THIS.get_or_init(|| Machine::on(idn_common::ports::CLOUD_SPEED))
                .clone(),
        )
    }

    /// One meeting on loopback port `port`.
    pub fn on(port: u16) -> Arc<Machine> {
        Arc::new(Machine {
            port,
            mine: Mutex::new(Vec::new()),
            next: AtomicU64::new(0),
            others: Mutex::default(),
            started: AtomicBool::new(false),
            told: Mutex::new(Vec::new()),
        })
    }

    /// A new counter of transfers here to the location `location` (its id); `changed` is
    /// called (on the machine's thread) whenever what the other programs have under way
    /// there changes ([`Counted::others`]).
    pub fn count(self: &Arc<Self>, location: &str, changed: Changed) -> Counted {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.mine.lock_ok().push(Mine {
            id,
            location: location.to_owned(),
            n: 0,
        });
        self.told.lock_ok().push(Tell {
            id,
            location: location.to_owned(),
            changed: Arc::from(changed),
        });
        Counted {
            machine: self.clone(),
            id,
            location: location.to_owned(),
        }
    }

    /// This program's transfers under way, as it says them to the others.
    fn here(&self) -> Counts {
        let mut all = Counts::new();
        for m in self.mine.lock_ok().iter() {
            // (What is no location's id would break the line.)
            if m.n > 0 && crate::location::id_ok(&m.location) {
                *all.entry(m.location.clone()).or_default() += m.n;
            }
        }
        all.values_mut().for_each(|n| *n = (*n).min(MOST));
        all
    }

    /// The meeting begun, once, when there is first something to share.
    fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("idn-storage-count".into())
            .spawn(move || run(&me));
        if spawned.is_err() {
            self.started.store(false, Ordering::SeqCst);
        }
    }

    fn set_others(&self, now: Counts) {
        let was = std::mem::replace(&mut *self.others.lock_ok(), now.clone());
        if was == now {
            return;
        }
        // (Called with nothing locked: one may let go of the last use of a counter, which
        // takes itself out of the list.)
        let told: Vec<_> = self
            .told
            .lock_ok()
            .iter()
            .filter(|t| was.get(&t.location) != now.get(&t.location))
            .map(|t| t.changed.clone())
            .collect();
        for changed in told {
            changed();
        }
    }
}

impl Counted {
    /// It has `n` transfers under way now.
    pub fn set(&self, n: usize) {
        if let Some(m) = self
            .machine
            .mine
            .lock_ok()
            .iter_mut()
            .find(|m| m.id == self.id)
        {
            m.n = n;
        }
        if n > 0 {
            self.machine.start();
        }
    }

    /// The transfers under way to its location that are not its own: the other counters' of
    /// this program, and the other programs'.
    pub fn others(&self) -> usize {
        let here: usize = self
            .machine
            .mine
            .lock_ok()
            .iter()
            .filter(|m| m.id != self.id && m.location == self.location)
            .map(|m| m.n)
            .sum();
        let others = self.machine.others.lock_ok();
        here + others.get(&self.location).copied().unwrap_or(0)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.machine.mine.lock_ok().retain(|m| m.id != self.id);
        let own = {
            let mut told = self.machine.told.lock_ok();
            let at = told.iter().position(|t| t.id == self.id);
            at.map(|i| told.remove(i))
        };
        // (With nothing locked: what it holds may be another counter's last use.)
        drop(own);
    }
}

/// A program connected to the one listening.
struct Peer {
    stream: TcpStream,
    buf: Vec<u8>,
    counts: Counts,
    heard: Instant,
    said: Option<(Counts, Instant)>,
}

impl Peer {
    fn new(stream: TcpStream) -> Option<Peer> {
        stream.set_nonblocking(true).ok()?;
        let _ = stream.set_nodelay(true);
        Some(Peer {
            stream,
            buf: Vec::new(),
            counts: Counts::new(),
            heard: Instant::now(),
            said: None,
        })
    }

    /// What it sent since the last look: its newest counts, if any. `false`: gone.
    fn hear(&mut self) -> bool {
        let mut chunk = [0u8; 512];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return false,
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    if self.buf.len() > LINE_MOST {
                        return false;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        while let Some(at) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=at).collect();
            let Some(counts) = read_line(&line[..at]) else {
                return false;
            };
            self.counts = counts;
            self.heard = Instant::now();
        }
        self.heard.elapsed() < SILENT
    }

    /// `counts` said when they changed, or [`EVERY`] passed. `false`: gone.
    fn say(&mut self, counts: &Counts) -> bool {
        if self
            .said
            .as_ref()
            .is_some_and(|(was, at)| was == counts && at.elapsed() < EVERY)
        {
            return true;
        }
        self.said = Some((counts.clone(), Instant::now()));
        self.stream.write_all(line(counts).as_bytes()).is_ok()
    }
}

/// What this program is in the meeting.
enum Role {
    Alone,
    Listening(TcpListener, Vec<Peer>),
    Connected(Peer),
}

/// The meeting, until the [`Machine`] is dropped.
fn run(machine: &Weak<Machine>) {
    let mut role = Role::Alone;
    let mut tried: Option<Instant> = None;
    loop {
        let Some(m) = machine.upgrade() else { return };
        let here = m.here();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, m.port));
        role = match role {
            Role::Alone => {
                m.set_others(Counts::new());
                if tried.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
                    Role::Alone
                } else {
                    tried = Some(Instant::now());
                    join(&addr)
                }
            }
            Role::Listening(l, mut peers) => {
                while let Ok((s, _)) = l.accept() {
                    match Peer::new(s) {
                        Some(p) if peers.len() < PROGRAMS => peers.push(p),
                        _ => {}
                    }
                }
                peers.retain_mut(Peer::hear);
                let mut theirs = Counts::new();
                for (id, n) in peers.iter().flat_map(|p| &p.counts) {
                    *theirs.entry(id.clone()).or_default() += (*n).min(MOST);
                }
                let mut total = theirs.clone();
                for (id, n) in here {
                    *total.entry(id).or_default() += n;
                }
                peers.retain_mut(|p| p.say(&total));
                m.set_others(theirs);
                Role::Listening(l, peers)
            }
            Role::Connected(mut p) => {
                if p.hear() && p.say(&here) {
                    // (The totals have this program's as it last said them.)
                    let mut others = p.counts.clone();
                    others.retain(|id, n| {
                        *n = n.saturating_sub(here.get(id).copied().unwrap_or(0));
                        *n > 0
                    });
                    m.set_others(others);
                    Role::Connected(p)
                } else {
                    tried = None;
                    Role::Alone
                }
            }
        };
        drop(m);
        std::thread::sleep(TICK);
    }
}

/// Connected to the program listening at `addr`, or listening there when none is.
fn join(addr: &SocketAddr) -> Role {
    if let Ok(s) = TcpStream::connect_timeout(addr, Duration::from_millis(200))
        && let Some(p) = Peer::new(s)
    {
        return Role::Connected(p);
    }
    match TcpListener::bind(addr) {
        Ok(l) if l.set_nonblocking(true).is_ok() => Role::Listening(l, Vec::new()),
        _ => Role::Alone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn until(what: &str, ok: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A port nobody listens on.
    fn free_port() -> u16 {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        l.local_addr().unwrap().port()
    }

    /// Three programs of one machine: each hears what the others have under way, a
    /// change within moments; counters of one program see each other at once; when the
    /// one listening ends, the rest meet again.
    #[test]
    fn programs_of_a_machine_hear_each_others_transfers() {
        let port = free_port();
        let changes = Arc::new(AtomicUsize::new(0));
        let program = || {
            let m = Machine::on(port);
            let c = changes.clone();
            let changed = move || {
                c.fetch_add(1, Ordering::Relaxed);
            };
            let counted = m.count("loc-a", Box::new(changed));
            (m, counted)
        };
        let (a, ac) = program();
        let (b, bc) = program();
        let (_c, cc) = program();
        // Nothing under way: nobody listens, nobody counts.
        assert_eq!((ac.others(), bc.others(), cc.others()), (0, 0, 0));
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        ac.set(1);
        bc.set(2);
        cc.set(0);
        cc.machine.start();
        until("heard", || {
            (ac.others(), bc.others(), cc.others()) == (2, 1, 3)
        });
        assert!(changes.load(Ordering::Relaxed) >= 3);
        // A second counter in program b: its own program's at once, the others' soon.
        let b2 = b.count("loc-a", Box::new(|| {}));
        assert_eq!(b2.others(), 3);
        b2.set(4);
        assert_eq!(bc.others(), 5);
        until("more", || ac.others() == 6 && cc.others() == 7);
        drop(b2);
        bc.set(0);
        until("fewer", || ac.others() == 0 && cc.others() == 1);
        // The first program ends (it was listening): the others find each other again.
        drop(ac);
        drop(a);
        bc.set(1);
        until("met again", || cc.others() == 1 && bc.others() == 0);
        cc.set(5);
        until("both ways", || bc.others() == 5);
    }

    /// Transfers to one location are no other's, in one program and between programs; who
    /// counts for another location isn't told of a change either.
    #[test]
    fn each_location_is_counted_by_itself() {
        let port = free_port();
        let (a, b) = (Machine::on(port), Machine::on(port));
        let told = Arc::new(AtomicUsize::new(0));
        let n = told.clone();
        let a_nas = a.count("loc-nas", Box::new(|| {}));
        let changed = move || {
            n.fetch_add(1, Ordering::Relaxed);
        };
        let a_drive = a.count("loc-drive", Box::new(changed));
        let b_nas = b.count("loc-nas", Box::new(|| {}));
        let b_other = b.count("loc-other", Box::new(|| {}));
        a_nas.set(1);
        a_drive.set(4);
        assert_eq!((a_nas.others(), a_drive.others()), (0, 0));
        b_nas.set(2);
        b_other.set(3);
        until("the same location's", || {
            a_nas.others() == 2 && b_nas.others() == 1
        });
        assert_eq!((a_drive.others(), b_other.others()), (0, 0));
        assert_eq!(told.load(Ordering::Relaxed), 0);
        b_nas.set(0);
        // (For a moment the totals may still hold what this program said before.)
        until("none there any more", || {
            a_nas.others() == 0 && b_nas.others() == 1
        });
    }

    /// Who is told of a change may let go of its counter there and then.
    #[test]
    fn a_counter_can_be_dropped_by_the_one_that_is_told() {
        let m = Machine::on(free_port());
        let held: Arc<Mutex<Option<Counted>>> = Arc::default();
        let (mine, told) = (held.clone(), Arc::new(AtomicUsize::new(0)));
        let first = m.count(
            "loc-a",
            Box::new(move || {
                let own = mine.lock_ok().take();
                drop(own);
            }),
        );
        *held.lock_ok() = Some(first);
        let n = told.clone();
        let _second = m.count(
            "loc-a",
            Box::new(move || {
                n.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let (done, ended) = std::sync::mpsc::channel();
        let its = m.clone();
        std::thread::spawn(move || {
            its.set_others(Counts::from([("loc-a".to_owned(), 1)]));
            let _ = done.send(());
        });
        ended
            .recv_timeout(Duration::from_secs(10))
            .expect("told without a deadlock");
        assert!(held.lock_ok().is_none());
        assert_eq!(told.load(Ordering::Relaxed), 1);
        assert_eq!(m.told.lock_ok().len(), 1);
    }

    #[test]
    fn a_line_is_read_as_it_was_said() {
        let counts = Counts::from([("loc-a".to_owned(), 2), ("loc-b".to_owned(), 11)]);
        assert_eq!(line(&counts), "loc-a=2 loc-b=11\n");
        assert_eq!(read_line(line(&counts).as_bytes()), Some(counts));
        assert_eq!(line(&Counts::new()), "\n");
        assert_eq!(read_line(b"\n"), Some(Counts::new()));
        for other in [&b"3"[..], b"loc-a=x", b"loc-a=1 GET", b"\xff=1"] {
            assert_eq!(read_line(other), None);
        }
        // The longest line fits in what is read.
        let long = |i: usize| (format!("{i:0>64}"), usize::MAX);
        assert!(line(&(0..100).map(long).collect()).len() < LINE_MOST);
    }
}
