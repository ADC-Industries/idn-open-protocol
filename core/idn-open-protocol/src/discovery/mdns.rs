//! The mDNS side of finding sources: the record cache and the querier's sockets (§5.1).

use super::dns::{Name, RData, TYPE_A, TYPE_PTR, TYPE_SRV, TYPE_TXT, name, name_eq};
use super::engine;
use super::*;
use idn_common::backoff::Backoff;
use std::collections::BTreeMap;
use std::net::{SocketAddrV4, UdpSocket};
use std::time::Instant;

// ---------------------------------------------------------------------------------------
// mDNS browser (§5.1).

/// Options for [`browse`] and [`find`].
#[derive(Debug, Clone, Default)]
pub struct BrowseOptions {
    /// The IPv4 address of the network interface to search on. `None`: all interfaces.
    pub interface: Option<Ipv4Addr>,
}

#[derive(Debug)]
pub(super) struct Instance {
    label: String,
    /// The instance's name as labels (a label may hold a '.', so the joined key can't be
    /// split back).
    name: Name,
    srv: Option<(Name, u16)>,
    txt: Option<Vec<Vec<u8>>>,
    /// Who named it first: it counts as that sender's.
    from: Option<IpAddr>,
    /// Last time any record of this instance was received.
    seen: Instant,
}

impl Default for Instance {
    fn default() -> Self {
        Instance {
            label: String::new(),
            name: Name::new(),
            srv: None,
            txt: None,
            from: None,
            seen: Instant::now(),
        }
    }
}

/// A host's addresses, each with when it was last heard.
#[derive(Debug)]
pub(super) struct HostAddrs {
    addrs: Vec<(Ipv4Addr, Instant)>,
    /// Who named it first.
    from: IpAddr,
}

/// The interface whose subnet a search prefers addresses on: the one searched on, or
/// the main one (that routes to the mDNS group).
pub(super) fn preferred_interface(iface: Option<Ipv4Addr>) -> Option<ifaces::Interface> {
    let addr = iface.or_else(|| responder::HostInfo::local(None).ok().map(|h| h.addr))?;
    ifaces::ipv4_multicast_interfaces()
        .into_iter()
        .find(|i| i.addr == addr)
}

/// mDNS state built from responses.
#[derive(Debug, Default)]
#[doc(hidden)]
pub struct Cache {
    pub(super) instances: BTreeMap<String, Instance>,
    /// Each host's addresses, and when each was last heard. A host on several networks
    /// announces each with its own address (and on this machine every one of them
    /// arrives, looped back).
    pub(super) hosts: BTreeMap<String, HostAddrs>,
    /// Addresses on this interface's subnet are preferred: the network searched on (or
    /// the main one).
    prefer: Option<ifaces::Interface>,
    /// Instances that said goodbye, and when. Records for them are ignored for a second
    /// (RFC 6762 §10.1): responses read from the browser's other socket may predate the
    /// goodbye and would otherwise bring the source back until it expires.
    gone: BTreeMap<String, Instant>,
    /// What a list shows has changed ([`Cache::take_changed`]).
    changed: bool,
    /// Records passed over or cut ([`Cache::limited`]).
    limited: u64,
}

/// Most instances and host addresses the mDNS cache keeps.
pub(super) const MAX_INSTANCES: usize = 1024;
pub(super) const MAX_HOSTS: usize = 1024;
/// Addresses kept per host.
const MAX_HOST_ADDRS: usize = 8;
/// Of those, the most one sender names (a machine has far fewer): the rest of the network's
/// sources are listed whatever it sends.
pub(super) const MAX_PER_SENDER: usize = 256;
/// The most strings of a source's TXT record kept, and the most bytes: the keys read
/// (§5.1.3) are a handful.
const MAX_TXT_STRINGS: usize = 64;
const MAX_TXT_BYTES: usize = 2048;

/// How long records for an instance are ignored after its goodbye.
pub(super) const GOODBYE_GRACE: Duration = Duration::from_secs(1);

/// What is kept of a TXT record: its strings that say something, up to the limits; and
/// whether any was left out for those.
fn kept_txt(strings: &[Vec<u8>]) -> (Vec<Vec<u8>>, bool) {
    let (mut kept, mut bytes) = (Vec::new(), 0);
    for s in strings.iter().filter(|s| !s.is_empty()) {
        bytes += s.len();
        if kept.len() == MAX_TXT_STRINGS || bytes > MAX_TXT_BYTES {
            return (kept, true);
        }
        kept.push(s.clone());
    }
    (kept, false)
}

/// Whether `m` has `k`, or room for it: under `most` in all and [`MAX_PER_SENDER`] of its
/// sender's (`own` says which are).
fn has_room<T>(m: &BTreeMap<String, T>, k: &str, most: usize, own: impl Fn(&T) -> bool) -> bool {
    m.contains_key(k) || (m.len() < most && m.values().filter(|x| own(x)).count() < MAX_PER_SENDER)
}

fn key(n: &[String]) -> String {
    n.join(".").to_ascii_lowercase()
}

impl Cache {
    /// A cache that prefers host addresses reachable through `iface` (an interface
    /// address), or through the main interface if `None`.
    pub fn preferring(iface: Option<Ipv4Addr>) -> Self {
        Cache {
            prefer: preferred_interface(iface),
            ..Default::default()
        }
    }

    /// Chooses the preferred interface again, as [`Cache::preferring`] does (the machine's
    /// interfaces changed). Whether it is another one now.
    pub(super) fn prefer_again(&mut self, iface: Option<Ipv4Addr>) -> bool {
        let now = preferred_interface(iface);
        let changed = now != self.prefer;
        self.prefer = now;
        changed
    }

    /// The address to use for the host kept as `k`: one on the preferred subnet, else the
    /// newest.
    fn addr_at(&self, k: &str) -> Option<Ipv4Addr> {
        let addrs = &self.hosts.get(k)?.addrs;
        let newest = |v: &mut dyn Iterator<Item = &(Ipv4Addr, Instant)>| {
            v.max_by_key(|(_, t)| *t).map(|(a, _)| *a)
        };
        self.prefer
            .as_ref()
            .and_then(|p| newest(&mut addrs.iter().filter(|(a, _)| p.contains(*a))))
            .or_else(|| newest(&mut addrs.iter()))
    }

    /// Whether the instance kept as `k` is a source with an address: one a list shows.
    fn shown(&self, k: &str) -> bool {
        let srv = self.instances.get(k).and_then(|i| i.srv.as_ref());
        srv.is_some_and(|(target, _)| self.hosts.contains_key(&key(target)))
    }

    /// Whether what a list shows has changed since this was last asked. (Most of what is
    /// heard says again what is known.)
    pub(super) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// The TXT strings kept of the instance `k`.
    #[cfg(test)]
    pub(super) fn txt_of(&self, k: &str) -> &[Vec<u8>] {
        self.instances[k].txt.as_deref().unwrap_or_default()
    }

    /// How many records were passed over, or a TXT record's strings cut, for a limit.
    pub(super) fn limited(&self) -> u64 {
        self.limited
    }

    /// Applies the records of one mDNS response, sent by `from`. TTL 0 ("goodbye") removes
    /// entries.
    pub fn apply(&mut self, msg: &dns::Message, from: IpAddr) {
        let service = name(SERVICE);
        let is_instance = |n: &[String]| n.len() == service.len() + 1 && name_eq(&n[1..], &service);
        self.gone.retain(|_, t| t.elapsed() < GOODBYE_GRACE);
        // An instance's goodbye anywhere in the message applies to all its records in it.
        for r in &msg.records {
            if let RData::Ptr(target) = &r.data
                && r.ttl == 0
                && name_eq(&r.name, &service)
                && is_instance(target)
                && self.gone.len() < MAX_INSTANCES
            {
                self.gone.insert(key(target), Instant::now());
            }
        }
        // Bounded: any host on the network can send records. Entries already known keep
        // being updated; new ones beyond a cap are ignored until others expire.
        for r in &msg.records {
            match &r.data {
                RData::Ptr(target) if name_eq(&r.name, &service) && is_instance(target) => {
                    let k = key(target);
                    if r.ttl == 0 || self.gone.contains_key(&k) {
                        self.changed |= self.shown(&k);
                        self.instances.remove(&k);
                    } else if let Some((e, new_label)) = self.instance(&k, target, from) {
                        e.seen = Instant::now();
                        self.changed |= new_label && self.shown(&k);
                    }
                }
                RData::Srv { port, target, .. } if is_instance(&r.name) => {
                    let k = key(&r.name);
                    if self.gone.contains_key(&k) {
                        continue;
                    }
                    let was = self.shown(&k);
                    if let Some((e, new_label)) = self.instance(&k, &r.name, from) {
                        e.seen = Instant::now();
                        let srv = (r.ttl != 0).then(|| (target.clone(), *port));
                        let other = new_label || e.srv != srv;
                        e.srv = srv;
                        self.changed |= other && (was || self.shown(&k));
                    }
                }
                RData::Txt(strings) if is_instance(&r.name) => {
                    let k = key(&r.name);
                    if self.gone.contains_key(&k) {
                        continue;
                    }
                    let (txt, cut) = kept_txt(strings);
                    if let Some((e, new_label)) = self.instance(&k, &r.name, from) {
                        let txt = (r.ttl != 0).then_some(txt);
                        let other = new_label || e.txt != txt;
                        e.txt = txt;
                        self.limited += u64::from(cut);
                        self.changed |= other && self.shown(&k);
                    }
                }
                RData::A(ip) => {
                    let k = key(&r.name);
                    let was = self.addr_at(&k);
                    if r.ttl == 0 {
                        if let Some(h) = self.hosts.get_mut(&k) {
                            h.addrs.retain(|(a, _)| a != ip);
                            if h.addrs.is_empty() {
                                self.hosts.remove(&k);
                            }
                        }
                    } else if has_room(&self.hosts, &k, MAX_HOSTS, |h| h.from == from) {
                        let v = &mut self
                            .hosts
                            .entry(k.clone())
                            .or_insert_with(|| HostAddrs {
                                addrs: Vec::new(),
                                from,
                            })
                            .addrs;
                        v.retain(|(a, _)| a != ip);
                        if v.len() >= MAX_HOST_ADDRS {
                            // The longest unheard goes.
                            let oldest = (0..v.len()).min_by_key(|&i| v[i].1).unwrap();
                            v.remove(oldest);
                        }
                        v.push((*ip, Instant::now()));
                    } else {
                        self.limited += 1;
                    }
                    self.changed |= was != self.addr_at(&k);
                }
                _ => {}
            }
        }
    }

    /// The instance `n`, kept as `k`, made when it is new and `from` has room for one more;
    /// and whether its label is written another way than before.
    fn instance(&mut self, k: &str, n: &Name, from: IpAddr) -> Option<(&mut Instance, bool)> {
        if !has_room(&self.instances, k, MAX_INSTANCES, |i| i.from == Some(from)) {
            self.limited += 1;
            return None;
        }
        let e = self
            .instances
            .entry(k.to_owned())
            .or_insert_with(|| Instance {
                from: Some(from),
                ..Instance::default()
            });
        let new_label = e.label != n[0];
        if e.name != *n {
            e.label = n[0].clone();
            e.name = n.clone();
        }
        Some((e, new_label))
    }

    /// Forgets instances and host addresses not heard from within `max_age` (no goodbye
    /// was received).
    /// Whether anything was forgotten.
    pub fn expire(&mut self, max_age: Duration) -> bool {
        let count = |c: &Cache| {
            (
                c.instances.len(),
                c.hosts.values().map(|h| h.addrs.len()).sum::<usize>(),
            )
        };
        let before = count(self);
        self.instances.retain(|_, i| i.seen.elapsed() < max_age);
        for h in self.hosts.values_mut() {
            h.addrs.retain(|(_, t)| t.elapsed() < max_age);
        }
        self.hosts.retain(|_, h| !h.addrs.is_empty());
        before != count(self)
    }

    /// Questions still needed to resolve every known instance.
    pub(super) fn missing(&self) -> Vec<(Name, u16)> {
        let mut q = Vec::new();
        for (k, inst) in &self.instances {
            let n = if inst.name.is_empty() {
                name(k)
            } else {
                inst.name.clone()
            };
            if inst.srv.is_none() {
                q.push((n.clone(), TYPE_SRV));
            }
            if inst.txt.is_none() {
                q.push((n, TYPE_TXT));
            }
            if let Some((target, _)) = &inst.srv
                && !self.hosts.contains_key(&key(target))
            {
                q.push((target.clone(), TYPE_A));
            }
        }
        q
    }

    /// Sources with a known SRV record.
    pub fn sources(&self) -> Vec<Source> {
        self.instances
            .values()
            .filter_map(|i| {
                let (target, port) = i.srv.as_ref()?;
                let (groups, routing, listing_port) = parse_txt(i.txt.as_deref().unwrap_or(&[]));
                let idn_ext = parse_txt_idn(i.txt.as_deref().unwrap_or(&[]));
                Some(Source {
                    name: i.label.clone(),
                    addr: self.addr_at(&key(target)).map(IpAddr::V4),
                    port: *port,
                    host: target.join("."),
                    groups,
                    routing,
                    listing_port,
                    idn_ext,
                })
            })
            .collect()
    }
}

/// This machine's name, as IDN names use it (upper case, "HOST (name)"): the kernel's
/// host name on Linux, the system's on another Unix (a service there has no variable of
/// it), else the `HOSTNAME` or `COMPUTERNAME` environment variable
/// (Windows), else "IDN".
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(system_hostname)
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty()))
        .map(|s| s.to_uppercase())
        .unwrap_or_else(|| "IDN".into())
}

/// `gethostname`, as [`own_name`] takes it.
#[cfg(unix)]
fn system_hostname() -> Option<String> {
    let mut b = [0u8; 256];
    // SAFETY: `b` is writable for the length given.
    if unsafe { libc::gethostname(b.as_mut_ptr().cast(), b.len()) } != 0 {
        return None;
    }
    let end = b.iter().position(|&c| c == 0)?;
    own_name(std::str::from_utf8(&b[..end]).ok()?)
}

/// The host name `s` without a `.local` at its end (macOS gives its Bonjour name); `None`
/// for one that names no machine (empty, or `localhost`: Android's, on every device).
#[cfg(unix)]
fn own_name(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s.strip_suffix(".local").unwrap_or(s);
    (!s.is_empty() && s != "localhost").then(|| s.to_owned())
}

#[cfg(not(unix))]
fn system_hostname() -> Option<String> {
    None
}

/// The browser's socket on the mDNS port (shared with the other programs on it), its
/// multicast sent through `iface`, never waiting in a read: the responder engine's socket
/// (hearing every group the host joined, as the browser always did), made non-blocking.
fn shared_socket(iface: Ipv4Addr) -> io::Result<UdpSocket> {
    let s = engine::socket(iface, false)?;
    s.set_nonblocking(true)?;
    Ok(s)
}

/// The mDNS sockets of a browser: a shared port-5353 socket joined on every interface,
/// plus one-shot sockets per interface (RFC 6762 §5.1). Queries go out on every IPv4
/// interface explicitly, so hosts without a multicast route still query (milestone 4).
/// Its queries and one-shot sockets are the lookup engine's, as [`engine::Ask::SOURCES`]
/// says.
pub(super) struct MdnsQuerier {
    /// The interface given; `None`: every one.
    interface: Option<Ipv4Addr>,
    pub(super) ifaces: Vec<Card>,
    pub(super) shared: Option<UdpSocket>,
    /// The interfaces `shared` has joined the mDNS group on.
    pub(super) joined: Vec<Card>,
    pub(super) oneshot: Vec<(Card, UdpSocket)>,
}

/// An interface: its address and the system's number for it ([`ifaces::Interface::index`]).
pub(super) type Card = (Ipv4Addr, u32);

/// Whether `list` has the interface `i`: with its address, and not a card that came back.
fn has(list: &[Card], i: &Card) -> bool {
    list.iter()
        .any(|l| l.0 == i.0 && ifaces::same_index(l.1, i.1))
}

/// The interfaces to use: the given one, else every multicast-capable IPv4 interface
/// (the unspecified address while there is none).
pub(super) fn mdns_interfaces(opts: &BrowseOptions) -> Vec<Card> {
    cards(mode(opts.interface).now())
}

fn mode(interface: Option<Ipv4Addr>) -> engine::Interfaces {
    interface.map_or(EVERY, engine::Interfaces::One)
}

fn cards(of: Vec<ifaces::Interface>) -> Vec<Card> {
    of.into_iter().map(|i| (i.addr, i.index)).collect()
}

/// Every interface; the unspecified address while there is none.
const EVERY: engine::Interfaces = engine::Interfaces::All {
    main: Some(Ipv4Addr::UNSPECIFIED),
};

impl MdnsQuerier {
    pub(super) fn open(opts: &BrowseOptions) -> io::Result<Self> {
        let mut q = MdnsQuerier {
            interface: opts.interface,
            ifaces: Vec::new(),
            shared: None,
            joined: Vec::new(),
            oneshot: Vec::new(),
        };
        q.use_interfaces(mdns_interfaces(opts));
        if q.oneshot.is_empty() && q.shared.is_none() {
            return Err(io::Error::other("could not open any mDNS socket"));
        }
        Ok(q)
    }

    /// Opens and joins what `now` needs, drops what it no longer has. A card that went away
    /// and came back with its address is joined, and asked through, anew.
    pub(super) fn use_interfaces(&mut self, now: Vec<Card>) {
        if self.shared.is_none() {
            self.shared = shared_socket(now[0].0).ok();
            self.joined.clear();
        }
        if let Some(s) = &self.shared {
            // The addresses gone first: the system takes a group once per interface, so an
            // interface's new address can't join while its old one is still in. (Joined
            // first, the new one was refused and the old one then left: a changed address
            // ended what this socket heard.)
            self.joined.retain(|i| {
                has(&now, i) || {
                    let _ = engine::leave_group(s, i.0, i.1);
                    false
                }
            });
            for &i in &now {
                if !has(&self.joined, &i) && s.join_multicast_v4(&MDNS_GROUP, &i.0).is_ok() {
                    self.joined.push(i);
                }
            }
            if self.joined.is_empty() {
                self.shared = None;
            }
        }
        self.oneshot.retain(|(i, _)| has(&now, i));
        for &i in &now {
            if !self.oneshot.iter().any(|(o, _)| has(&[*o], &i))
                && let Ok(s) = engine::asking_socket(i.0, &engine::Ask::SOURCES)
            {
                self.oneshot.push((i, s));
            }
        }
        self.ifaces = now;
    }

    /// Picks up interfaces that came up or went away (DHCP
    /// finishing after start, a cable plugged in, a VPN), from the program's shared look at
    /// them ([`ifaces::watched`]); with an interface given, that one when it comes back. One
    /// that couldn't be joined is tried again each time.
    /// Returns whether one was added, or joined at last.
    pub(super) fn refresh(&mut self) -> bool {
        let now = cards(mode(self.interface).watched());
        let complete = self.shared.is_some() && now.iter().all(|i| has(&self.joined, i));
        if now == self.ifaces && complete {
            return false;
        }
        let added = now.iter().any(|i| !has(&self.ifaces, i));
        let had = self.joined.clone();
        self.use_interfaces(now);
        added || self.joined.iter().any(|i| !has(&had, i))
    }

    /// Sends the PTR query plus follow-ups for what the cache still lacks. Fails only if
    /// nothing could be sent on any interface.
    pub(super) fn query(&self, cache: &Cache) -> io::Result<()> {
        let mut qs = vec![(name(SERVICE), TYPE_PTR)];
        qs.extend(cache.missing());
        self.send_all(&engine::query_datagrams(&qs, &engine::Ask::SOURCES))
    }

    /// Sends the queries `pkts` ([`Self::send_out`]). Fails only if nothing could be sent
    /// on any interface.
    pub(super) fn send_all(&self, pkts: &[Vec<u8>]) -> io::Result<()> {
        let (mut sent, mut last_err) = (0, None);
        let mut record = |r: io::Result<usize>| match r {
            Ok(_) => sent += 1,
            Err(e) => last_err = Some(e),
        };
        for q in pkts {
            self.send_out(q, &mut record);
        }
        if sent == 0 {
            let e = last_err.map_or_else(|| "no interface".to_owned(), |e| e.to_string());
            return Err(io::Error::other(format!(
                "mDNS query could not be sent on any interface ({e}); try --iface"
            )));
        }
        Ok(())
    }

    /// Sends the query `q` to the mDNS group from every one-shot socket, then from the
    /// shared one out through each interface; each try's result to `record`.
    fn send_out(&self, q: &[u8], mut record: impl FnMut(io::Result<usize>)) {
        let dest = SocketAddr::V4(SocketAddrV4::new(MDNS_GROUP, MDNS_PORT));
        for (_, s) in &self.oneshot {
            record(s.send_to(q, dest));
        }
        if let Some(s) = &self.shared {
            for (i, _) in &self.ifaces {
                let r = socket2::SockRef::from(s).set_multicast_if_v4(i);
                record(r.and_then(|_| s.send_to(q, dest)));
            }
        }
    }

    /// Passes every queued response to `f`, with who sent it; returns whether anything arrived.
    pub(super) fn each_response(&self, mut f: impl FnMut(&dns::Message, IpAddr)) -> bool {
        let mut buf = [0u8; 9000];
        let mut got = false;
        for s in self
            .shared
            .iter()
            .chain(self.oneshot.iter().map(|(_, s)| s))
        {
            // At most 256 per socket per call: a flood (a switching loop replicating
            // multicast) must not starve queries, expiry and the stop check.
            for _ in 0..256 {
                let Ok((n, from)) = s.recv_from(&mut buf) else {
                    break;
                };
                got = true;
                if let Some(m) = dns::parse(&buf[..n]).filter(|m| m.is_response()) {
                    f(&m, from.ip());
                }
            }
        }
        got
    }

    /// Applies every queued response to `cache`; returns whether anything arrived.
    pub(super) fn drain(&self, cache: &mut Cache) -> bool {
        self.each_response(|m, from| cache.apply(m, from))
    }
}

/// Browses for NDI sources for up to `timeout`, stopping early when `done` returns true
/// for the sources found so far.
#[doc(hidden)]
pub fn browse_until(
    timeout: Duration,
    opts: &BrowseOptions,
    mut done: impl FnMut(&[Source]) -> bool,
) -> io::Result<Vec<Source>> {
    let q = MdnsQuerier::open(opts)?;
    let mut cache = Cache::preferring(opts.interface);
    let start = Instant::now();
    let mut next_query = start;
    let mut pace = Backoff::new(Duration::from_millis(250), Duration::from_secs(1));
    let mut first = true;
    loop {
        let now = Instant::now();
        if now >= next_query {
            let r = q.query(&cache);
            if first {
                r?;
                first = false;
            }
            next_query = now + pace.next();
        }
        let got = q.drain(&mut cache);
        let sources = cache.sources();
        if done(&sources) || start.elapsed() >= timeout {
            return Ok(sources);
        }
        if !got {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_system_name_is_taken_without_local() {
        assert_eq!(own_name("Studio-Mac.local").as_deref(), Some("Studio-Mac"));
        assert_eq!(own_name(" booth\n").as_deref(), Some("booth"));
        for none in ["", " ", ".local", "localhost", "localhost.local"] {
            assert_eq!(own_name(none), None, "{none:?}");
        }
    }
}
