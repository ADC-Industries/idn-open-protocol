//! How many transfers the other programs of this machine have under way ([`Machine`]), so
//! that a plan's speed is shared by all of them ([`crate::Speed`]): a Site Manager's
//! backup, a Node's backup and library sync, a check of the copies, each in a program of
//! its own, together stay within the limit.
//!
//! The programs meet on a loopback TCP port ([`idn_common::ports::CLOUD_SPEED`]): the
//! first to need it listens, the others connect to it. Each says how many transfers it
//! has under way (a line `N`, when that changes and every [`EVERY`]); the one listening
//! answers each with the machine's total (a line `T`). One that falls silent for
//! [`SILENT`] counts for nothing; when the listener ends, another takes its place. A
//! program alone, or one that can't use the port, shares with nobody: its own limit, as
//! before.

use idn_common::sync::LockOk as _;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// How often a count is said again while nothing changes.
const EVERY: Duration = Duration::from_secs(2);
/// A program not heard for this long counts for nothing.
const SILENT: Duration = Duration::from_secs(6);
/// One look at the sockets.
const TICK: Duration = Duration::from_millis(100);
/// The most transfers one program is counted for, and the most programs heard.
const MOST: usize = 64;
const PROGRAMS: usize = 32;

/// What is told when the others' count changes.
type Changed = Box<dyn Fn() + Send + Sync>;

/// The transfers under way on this machine, in this program and the others.
pub struct Machine {
    port: u16,
    /// This program's, by who counts them ([`Machine::count`]).
    mine: Mutex<Vec<(u64, usize)>>,
    next: AtomicUsize,
    /// The other programs', as last heard.
    others: AtomicUsize,
    started: AtomicBool,
    told: Mutex<Vec<(u64, Changed)>>,
}

/// One counting its transfers into a [`Machine`]; dropped, they count no more.
pub struct Counted {
    machine: Arc<Machine>,
    id: u64,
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
            next: AtomicUsize::new(0),
            others: AtomicUsize::new(0),
            started: AtomicBool::new(false),
            told: Mutex::new(Vec::new()),
        })
    }

    /// A new counter of transfers here; `changed` is called (on the machine's thread)
    /// whenever what the others have under way changes ([`Counted::others`]).
    pub fn count(self: &Arc<Self>, changed: Changed) -> Counted {
        let id = self.next.fetch_add(1, Ordering::Relaxed) as u64;
        self.mine.lock_ok().push((id, 0));
        self.told.lock_ok().push((id, changed));
        Counted {
            machine: self.clone(),
            id,
        }
    }

    /// This program's transfers under way.
    fn here(&self) -> usize {
        self.mine.lock_ok().iter().map(|(_, n)| n).sum()
    }

    /// The meeting begun, once, when there is first something to share.
    fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("idn-cloud-machine".into())
            .spawn(move || run(&me));
        if spawned.is_err() {
            self.started.store(false, Ordering::SeqCst);
        }
    }

    fn set_others(&self, n: usize) {
        if self.others.swap(n, Ordering::SeqCst) != n {
            for (_, f) in self.told.lock_ok().iter() {
                f();
            }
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
            .find(|(i, _)| *i == self.id)
        {
            m.1 = n;
        }
        if n > 0 {
            self.machine.start();
        }
    }

    /// The transfers under way that are not its own: the other counters' of this
    /// program, and the other programs'.
    pub fn others(&self) -> usize {
        let here: usize = self
            .machine
            .mine
            .lock_ok()
            .iter()
            .filter(|(i, _)| *i != self.id)
            .map(|(_, n)| n)
            .sum();
        here + self.machine.others.load(Ordering::SeqCst)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.machine.mine.lock_ok().retain(|(i, _)| *i != self.id);
        self.machine.told.lock_ok().retain(|(i, _)| *i != self.id);
    }
}

/// A program connected to the one listening.
struct Peer {
    stream: TcpStream,
    buf: Vec<u8>,
    count: usize,
    heard: Instant,
    said: Option<(usize, Instant)>,
}

impl Peer {
    fn new(stream: TcpStream) -> Option<Peer> {
        stream.set_nonblocking(true).ok()?;
        let _ = stream.set_nodelay(true);
        Some(Peer {
            stream,
            buf: Vec::new(),
            count: 0,
            heard: Instant::now(),
            said: None,
        })
    }

    /// What it sent since the last look: its newest number, if any. `false`: gone.
    fn hear(&mut self) -> bool {
        let mut chunk = [0u8; 64];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return false,
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    if self.buf.len() > 256 {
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
            let Some(n) = std::str::from_utf8(&line[..at])
                .ok()
                .and_then(|t| t.trim().parse::<usize>().ok())
            else {
                return false;
            };
            self.count = n;
            self.heard = Instant::now();
        }
        self.heard.elapsed() < SILENT
    }

    /// `n` said when it changed, or [`EVERY`] passed. `false`: gone.
    fn say(&mut self, n: usize) -> bool {
        if self
            .said
            .is_some_and(|(was, at)| was == n && at.elapsed() < EVERY)
        {
            return true;
        }
        self.said = Some((n, Instant::now()));
        self.stream.write_all(format!("{n}\n").as_bytes()).is_ok()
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
        let here = m.here().min(MOST);
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, m.port));
        role = match role {
            Role::Alone => {
                m.set_others(0);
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
                let theirs: usize = peers.iter().map(|p| p.count.min(MOST)).sum();
                let total = here + theirs;
                peers.retain_mut(|p| p.say(total));
                m.set_others(theirs);
                Role::Listening(l, peers)
            }
            Role::Connected(mut p) => {
                if p.hear() && p.say(here) {
                    // (The total has this program's as it last said it.)
                    m.set_others(p.count.saturating_sub(here));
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
            let counted = m.count(Box::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            }));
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
        let b2 = b.count(Box::new(|| {}));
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
}
