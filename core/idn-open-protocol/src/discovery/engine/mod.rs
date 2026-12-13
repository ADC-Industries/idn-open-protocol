//! The mDNS responder engine (RFC 6762, DNS-SD RFC 6763) every IDN responder runs on: the
//! NDI/IDN sources' (`discovery::responder`), other DNS-SD services'
//! (`discovery::service`) and a network-audio device's (`idn-aoip-device`'s `mdns`).
//!
//! It answers queries (known answers held back, QU and one-shot replies, the rates of
//! RFC 6762 kept to), announces new and changed instances, says goodbye to those that go
//! and at the end, follows the interfaces, holds records of the program's own (multicast
//! groups) and passes the responses it hears to whoever in the program asked. What differs
//! between its users is in [`Config`] and in the [`Entry`]s they publish.
//!
//! The pure parts (the answer to a query, the datagrams, the announcement schedule) are in
//! `answer` and `schedule`, tested on their own; this file is the socket and the thread.
//!
//! The lookup side its users share (the queries they send, reading where an instance is
//! from an answer, the socket they ask from) is in `lookup` and `net`, what differs
//! between them in [`Ask`] and [`Pick`].

mod answer;
mod lookup;
mod net;
mod schedule;
#[cfg(test)]
mod tests;

pub use answer::*;
pub use lookup::*;
pub use net::{Interfaces, asking_socket, socket};
pub use schedule::{BURST_EVERY, Schedule};

use crate::discovery::dns::{self, Message, Name, Record};
use idn_common::sync::LockOk as _;
use net::Net;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How a responder runs: what differs between the engine's users. Each user keeps what
/// it sent before they shared the engine: the device (`idn-aoip-device`), the NDI sources
/// (`discovery::responder`) and the DNS-SD services (`discovery::service`).
#[derive(Debug, Clone)]
pub struct Config {
    /// The interfaces it answers and announces on.
    pub interfaces: Interfaces,
    /// Its host name is the machine's own, owned by the system's responder too (see
    /// [`Host::shared`]): the NDI sources and the DNS-SD services; not the device.
    pub shared_host: bool,
    /// Times a new or changed instance is announced, a second apart (RFC 6762 §8.3: at
    /// least two): the device and the NDI sources 2, the DNS-SD services 3.
    pub repeats: u32,
    /// Everything announced again this often (none: only when something changes): the
    /// DNS-SD services every minute; the others none.
    pub reannounce: Option<Duration>,
    /// How often the interfaces are looked at again (with [`Interfaces::All`]): the NDI
    /// sources 5 s, the DNS-SD services a minute (the device has one interface).
    pub rescan: Duration,
    /// How it answers ([`Rules::DEVICE`], [`Rules::SOURCES`]).
    pub rules: Rules,
    /// Only the mDNS groups this socket joined, on its interfaces, are heard (Linux
    /// `IP_MULTICAST_ALL` off; bug run K3-1: every interface's mDNS came in where any
    /// program had joined it, and devices' addresses flipped between networks): the device.
    /// Not the NDI sources or the DNS-SD services, which always heard every group the host
    /// joined (with `--iface`, queries from the host's other networks too) and answer them
    /// as before.
    pub own_groups_only: bool,
    /// Every instance announced again (all of them, [`Config::repeats`] times, on every
    /// interface) on any change and when an interface comes up, and the periodic
    /// announcement ([`Config::reannounce`]) counted from the last of them: the DNS-SD
    /// services, as they always did. The others announce only what is new or changed, and
    /// a new interface on its own.
    pub refresh_all: bool,
    /// Its thread's name (at most 15 characters: Linux cuts it there).
    pub thread_name: String,
}

/// The responses a responder hears, for a browser in the same program (bug run I3-12: a
/// second socket on 5353 in one process took a share of the unicast datagrams, so some
/// never reached the responder), and its socket to ask from.
pub struct Heard {
    /// The responses, with who sent them.
    pub rx: Receiver<(Message, Ipv4Addr)>,
    /// The responder's socket.
    pub socket: Arc<UdpSocket>,
}

/// What a responder publishes now.
#[derive(Debug, Default)]
struct Content {
    /// The instances.
    entries: Vec<Entry>,
    /// The host their SRVs name.
    host: Host,
    /// Records of its own held (a multicast group's name), with their additional records.
    held: Vec<Group>,
    /// The host's address is answered with no instance ([`Rules::lone_host`]).
    lone_host: bool,
    /// The service types its instances are under (their names end with one).
    suffixes: Vec<Name>,
    /// Its other names: the host's, the held records'.
    exact: Vec<Name>,
}

impl Content {
    /// `suffixes` and `exact` again, after a change.
    fn refresh_names(&mut self) {
        (self.suffixes, self.exact) = names_of(&self.entries, &self.host, &self.held);
    }

    /// The record set on the interface with the address `addr`.
    fn record_set(&self, addr: Ipv4Addr) -> RecordSet {
        record_set(&self.entries, &self.host, addr, self.lone_host)
    }

    /// The keys of every instance.
    fn keys(&self) -> Vec<String> {
        self.entries.iter().map(Entry::key).collect()
    }
}

/// The names a responder's records are under, for [`may_be_ours`]: (the service types of
/// `entries`, the host's name and the `held` records' names). The host's name is there
/// even with nothing published (a query for it then is looked at, as the responders always
/// did, and answered only with [`Rules::lone_host`]).
fn names_of(entries: &[Entry], host: &Host, held: &[Group]) -> (Vec<Name>, Vec<Name>) {
    let mut suffixes: Vec<Name> = Vec::new();
    for e in entries {
        if !suffixes.iter().any(|x| dns::name_eq(x, &e.service)) {
            suffixes.push(e.service.clone());
        }
    }
    let mut exact = vec![host.name()];
    for g in held {
        exact.extend(g.records.iter().map(|r| r.name.clone()));
    }
    (suffixes, exact)
}

/// What the engine's thread and its handle share.
struct Inner {
    net: Net,
    config: Config,
    content: Mutex<Content>,
    schedule: Mutex<Schedule>,
    /// Who else in the program takes the responses heard ([`Engine::tap`]).
    taps: Mutex<Vec<SyncSender<(Message, Ipv4Addr)>>>,
    stop: AtomicBool,
}

/// A running responder: answers and announces until dropped, then says goodbye.
pub struct Engine {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    /// Starts answering for `entries` under the host label `host`; they are announced at
    /// once (and again as [`Config::repeats`] says).
    pub fn start(config: Config, host: String, entries: Vec<Entry>) -> io::Result<Engine> {
        let main = config.interfaces.main();
        let sock = socket(main.unwrap_or(Ipv4Addr::UNSPECIFIED), config.own_groups_only)?;
        let net = Net::new(sock, config.interfaces);
        if net.rescan().is_empty()
            && let Some(a) = main
        {
            // Not even the main interface could be joined: report why.
            net.sock.join_multicast_v4(&crate::discovery::MDNS_GROUP, &a)?;
        }
        let mut schedule = Schedule::new(config.repeats);
        schedule.add(entries.iter().map(Entry::key));
        let mut content = Content {
            entries,
            host: Host {
                label: host,
                shared: config.shared_host,
            },
            held: Vec::new(),
            lone_host: config.rules.lone_host,
            suffixes: Vec::new(),
            exact: Vec::new(),
        };
        content.refresh_names();
        let inner = Arc::new(Inner {
            net,
            content: Mutex::new(content),
            schedule: Mutex::new(schedule),
            taps: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            config,
        });
        let thread = {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name(inner.config.thread_name.clone())
                .spawn(move || inner.run())?
        };
        Ok(Engine {
            inner,
            thread: Some(thread),
        })
    }

    /// The instances published from now on, under the host label `host`: goodbyes for
    /// those that went (every old one, and the old host's address, when the host changed),
    /// the new and changed ones announced (their SRV and TXT flush the old). One whose TXT
    /// or port changed isn't said goodbye to (bug run I3-4: controllers saw a channel go
    /// and come back).
    pub fn set(&self, entries: Vec<Entry>, host: String) {
        let i = &self.inner;
        let new: Vec<String> = {
            // The new ones stored in the same hold as the old are read, and the goodbyes
            // sent in it: the thread can't answer or announce from the old ones after them
            // (bug run N2-3: a renamed instance announced again just after its goodbye).
            let mut c = i.content.lock_ok();
            let old_host = c.host.clone();
            let same_host = old_host.label == host;
            let old = std::mem::replace(&mut c.entries, entries);
            c.host.label = host;
            c.refresh_names();
            let gone: Vec<Entry> = old
                .iter()
                .filter(|o| {
                    !same_host || !c.entries.iter().any(|n| dns::name_eq(&n.name(), &o.name()))
                })
                .cloned()
                .collect();
            let new = if i.config.refresh_all {
                c.keys()
            } else {
                c.entries
                    .iter()
                    .filter(|n| !same_host || !old.contains(n))
                    .map(Entry::key)
                    .collect()
            };
            // The old host's address goodbye only when the host changed.
            i.goodbye(&gone, &old_host, !same_host);
            new
        };
        // Announced by the thread, as they are when it sends (bug run K1-4, K3-3).
        self.announce(new);
    }

    /// Announces the instances named by `keys` ([`Entry::key`]) again, as they are when
    /// the thread sends, [`Config::repeats`] times: the NDI sources' re-added source,
    /// announced again as it always was (it refreshes caches that dropped it).
    pub fn announce(&self, keys: Vec<String>) {
        if !keys.is_empty() {
            self.inner.schedule.lock_ok().add(keys);
        }
    }

    /// Holds `rec`, a record of the program's own (a multicast group's name): announced
    /// now, answered with `extra` as additional records, and said goodbye to at the end.
    pub fn hold(&self, rec: Record, extra: Vec<Record>) {
        let i = &self.inner;
        let mut c = i.content.lock_ok();
        if !c.held.iter().any(|g| g.records.iter().any(|r| same_record(r, &rec))) {
            c.held.push(Group {
                records: vec![rec.clone()],
                extra,
                with_host: false,
            });
            c.refresh_names();
        }
        i.net
            .multicast_all(&dns::encode_response(0, &[rec], &[]));
    }

    /// Lets a held record go: `rec` (its name and type) no longer answered, and its goodbye
    /// (TTL 0) sent, held or not.
    pub fn let_go(&self, rec: Record) {
        let i = &self.inner;
        let mut c = i.content.lock_ok();
        c.held
            .retain(|g| !g.records.iter().any(|r| same_record(r, &rec)));
        c.refresh_names();
        let bye = Record { ttl: 0, ..rec };
        i.net
            .multicast_all(&dns::encode_response(0, &[bye], &[]));
    }

    /// The responses heard on its socket, from now on, and the socket (bug run I3-12).
    pub fn tap(&self) -> Heard {
        // Room for every device's channel answers at once while a browser resolves (bug
        // run J3-8: goodbyes were dropped from a 256-deep tap).
        let (tx, rx) = std::sync::mpsc::sync_channel(4096);
        self.inner.taps.lock_ok().push(tx);
        Heard {
            rx,
            socket: self.inner.net.sock.clone(),
        }
    }

    /// Goodbyes for everything published now, which stays published: for a process about
    /// to exit on a signal (`crate::shutdown`).
    pub fn goodbye_hook(&self) -> impl Fn() + Send + Sync + 'static {
        let i = self.inner.clone();
        move || {
            let c = i.content.lock_ok();
            i.goodbye(&c.entries, &c.host, true);
        }
    }
}

impl Drop for Engine {
    /// Goodbyes for everything, then the thread stopped.
    fn drop(&mut self) {
        let i = &self.inner;
        i.stop.store(true, Ordering::Relaxed);
        // Nothing answered after the goodbyes (bug run K3-9: the thread answered with live
        // records once more, and caches kept the device).
        let c = std::mem::take(&mut *i.content.lock_ok());
        i.goodbye(&c.entries, &c.host, true);
        // The records it held go too (bug run I3-11).
        let held: Vec<Record> = c
            .held
            .iter()
            .flat_map(|g| g.records.iter())
            .map(|r| Record {
                ttl: 0,
                ..r.clone()
            })
            .collect();
        if !held.is_empty() {
            i.net
                .multicast_all(&dns::encode_response(0, &held, &[]));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The same record: name and type.
fn same_record(a: &Record, b: &Record) -> bool {
    a.rtype == b.rtype && dns::name_eq(&a.name, &b.name)
}

/// The thread's own state.
struct State {
    buf: Vec<u8>,
    sent: Sent,
    /// Whether an address is on this host's networks, and when that was looked up.
    on_link: HashMap<Ipv4Addr, (Instant, bool)>,
    next_scan: Instant,
    /// When everything is announced again (with [`Config::reannounce`]).
    next_all: Option<Instant>,
    /// Interfaces that came up later, and when they get their second announcement.
    late: Vec<(Ipv4Addr, Instant)>,
}

impl Inner {
    /// Goodbyes (TTL 0) for `entries` under `host` on every interface; with `with_host`,
    /// for the host's address too (unless it is shared).
    fn goodbye(&self, entries: &[Entry], host: &Host, with_host: bool) {
        if entries.is_empty() {
            return;
        }
        let target = host.name();
        let groups: Vec<Vec<Record>> = entries.iter().map(|e| e.records(&target, true)).collect();
        for iface in self.net.addrs() {
            let h = if with_host {
                host.record(iface, true)
            } else {
                None
            };
            self.net
                .multicast(iface, announcement(&groups, h.as_ref(), self.config.rules.host));
        }
    }

    /// Announces the entries of `c` named (all: none) on every interface (or those in
    /// `only`), each with that interface's address.
    fn announce(&self, c: &Content, names: Option<&[String]>, only: Option<&[Ipv4Addr]>) {
        let target = c.host.name();
        let groups: Vec<Vec<Record>> = c
            .entries
            .iter()
            .filter(|e| {
                names.is_none_or(|n| {
                    let k = e.key();
                    n.iter().any(|x| x.eq_ignore_ascii_case(&k))
                })
            })
            .map(|e| e.records(&target, false))
            .collect();
        if groups.is_empty() {
            return;
        }
        for iface in self
            .net
            .addrs()
            .into_iter()
            .filter(|a| only.is_none_or(|o| o.contains(a)))
        {
            let h = c.host.record(iface, false);
            self.net
                .multicast(iface, announcement(&groups, h.as_ref(), self.config.rules.host));
        }
    }

    /// The thread: announces, follows the interfaces and answers until stopped. It must
    /// outlive any one packet: an internal error on one is logged and it goes on (a dead
    /// responder makes everything it publishes unfindable).
    fn run(&self) {
        let now = Instant::now();
        let mut st = State {
            buf: vec![0u8; 9000],
            sent: Sent::default(),
            on_link: HashMap::new(),
            next_scan: now + self.config.rescan,
            next_all: self.config.reannounce.map(|d| now + d),
            late: Vec::new(),
        };
        loop {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while !self.stop.load(Ordering::Relaxed) {
                    self.turn(&mut st);
                }
            }));
            if r.is_ok() || self.stop.load(Ordering::Relaxed) {
                break;
            }
            crate::log::log("mDNS responder: internal error on a packet; going on");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// One turn of the thread: what is due sent, then one datagram waited for (at most
    /// the socket's read timeout) and answered.
    fn turn(&self, st: &mut State) {
        let now = Instant::now();
        // Every packet is built and sent while `content` is held, so a goodbye from `set`
        // can never be overtaken by a stale announcement or answer.
        let due = self.schedule.lock_ok().due(now);
        if let Some(names) = due {
            self.announce(&self.content.lock_ok(), Some(names.as_slice()), None);
            if self.config.refresh_all {
                // The periodic announcement a while after the last burst.
                st.next_all = self.config.reannounce.map(|d| now + d);
            }
        }
        if st.next_all.is_some_and(|t| now >= t) {
            st.next_all = self.config.reannounce.map(|d| now + d);
            self.announce(&self.content.lock_ok(), None, None);
        }
        if now >= st.next_scan {
            st.next_scan = now + self.config.rescan;
            let added = self.net.rescan();
            if !added.is_empty() && self.config.refresh_all {
                // Everything again, on every interface.
                let keys = self.content.lock_ok().keys();
                if !keys.is_empty() {
                    self.schedule.lock_ok().add(keys);
                }
            } else if !added.is_empty() {
                self.announce(&self.content.lock_ok(), None, Some(added.as_slice()));
                st.late
                    .extend(added.into_iter().map(|a| (a, now + Duration::from_secs(1))));
            }
        }
        let late: Vec<Ipv4Addr> = st
            .late
            .iter()
            .filter(|(_, t)| now >= *t)
            .map(|(a, _)| *a)
            .collect();
        if !late.is_empty() {
            st.late.retain(|(_, t)| now < *t);
            self.announce(&self.content.lock_ok(), None, Some(late.as_slice()));
        }
        let (n, from) = match self.net.sock.recv_from(&mut st.buf) {
            Ok(got) => got,
            // (A read timeout, as Windows tells it too: nothing came; bug run B.)
            Err(e) if idn_common::backoff::retry_at_once(&e) => return,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(200));
                return;
            }
        };
        let Some(m) = dns::parse(&st.buf[..n]) else {
            return;
        };
        let std::net::IpAddr::V4(from_ip) = from.ip() else {
            return;
        };
        // A response: for whoever in the program asked to hear them.
        if m.is_response() {
            let mut t = self.taps.lock_ok();
            if !t.is_empty() {
                t.retain(|tx| {
                    !matches!(
                        tx.try_send((m.clone(), from_ip)),
                        Err(TrySendError::Disconnected(_))
                    )
                });
            }
            return;
        }
        {
            let c = self.content.lock_ok();
            if !may_be_ours(&m, &c.suffixes, &c.exact) {
                return;
            }
        }
        // The asker's link is looked up (maybe a walk of the system's interfaces) without
        // the content lock, so set and announce don't wait on it (bug run 2026-12).
        let now = Instant::now();
        let rules = &self.config.rules;
        // (With Reach::Anywhere, nobody is looked up.)
        let on_link =
            rules.reach == Reach::Anywhere || self.net.on_link(from_ip, &mut st.on_link, now);
        // Answered with the address of the interface the asker is on.
        let Some(iface) = self.net.iface_for(from_ip) else {
            return;
        };
        let c = self.content.lock_ok();
        let out = reply(
            &m,
            from,
            on_link,
            iface,
            || c.record_set(iface),
            &c.held,
            rules,
            &mut st.sent,
            now,
        );
        if !out.is_empty() {
            self.net.send_each(iface, &out);
        }
    }
}
