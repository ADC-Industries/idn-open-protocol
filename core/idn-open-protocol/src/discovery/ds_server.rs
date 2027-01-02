//! A minimal Discovery Server (spec chapter 8): the source protocol (§8.2) and the
//! receiver protocol (§8.3), one thread per client connection.

use super::ds::{MsgReader, Subject, deobfuscate, obfuscate};
use crate::access::limits::{ConnSlots, Full, address_key};
use crate::xml::{self, Element};
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A client's outgoing messages, written by its own thread. Handlers only queue while
/// holding the server state, so a client that stops reading can't stall the others
/// (writing under the state lock froze the whole server behind one sleeping laptop). A
/// client that falls more than [`Outbox::MAX`] behind, or whose writes time out, is
/// disconnected.
struct Outbox {
    q: Mutex<(VecDeque<Vec<u8>>, usize, bool)>,
    ready: Condvar,
    sock: TcpStream,
}

type Writer = Arc<Outbox>;

impl Outbox {
    /// Bytes queued for one client before it is dropped.
    const MAX: usize = 4 << 20;
    const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

    fn start(sock: &TcpStream) -> io::Result<Writer> {
        let w = Arc::new(Outbox {
            q: Mutex::default(),
            ready: Condvar::new(),
            sock: sock.try_clone()?,
        });
        let (out, mut sock) = (w.clone(), sock.try_clone()?);
        sock.set_write_timeout(Some(Self::WRITE_TIMEOUT))?;
        std::thread::spawn(move || {
            loop {
                let msg = {
                    let mut g = out.q.lock_ok();
                    loop {
                        if let Some(m) = g.0.pop_front() {
                            g.1 -= m.len();
                            break Some(m);
                        }
                        if g.2 {
                            break None;
                        }
                        g = out
                            .ready
                            .wait(g)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                };
                match msg {
                    Some(m) if sock.write_all(&m).is_ok() => {}
                    // Closed and drained, or the client stopped reading.
                    _ => return out.close(),
                }
            }
        });
        Ok(w)
    }

    /// Queues one message (NUL-terminated on the wire).
    fn push(&self, xml: &str) {
        let mut g = self.q.lock_ok();
        if g.2 {
            return;
        }
        if g.1 + xml.len() + 1 > Self::MAX {
            drop(g);
            return self.close();
        }
        let mut b = xml.as_bytes().to_vec();
        b.push(0);
        g.1 += b.len();
        g.0.push_back(b);
        self.ready.notify_one();
    }

    /// Stops the writer and disconnects the client, which ends its handler too.
    fn close(&self) {
        let mut g = self.q.lock_ok();
        g.2 = true;
        g.0.clear();
        g.1 = 0;
        self.ready.notify_one();
        let _ = self.sock.shutdown(Shutdown::Both);
    }

    /// Lets the writer finish what is queued, then stop.
    fn finish(&self) {
        self.q.lock_ok().2 = true;
        self.ready.notify_one();
    }
}

/// A source registered: its element, with that one's length as text, and the address it
/// counts against ([`address_key`]).
struct Source {
    e: Element,
    bytes: usize,
    from: IpAddr,
}

struct Advert {
    subject: Subject,
    items: Vec<Element>,
    /// The items' length as text together, and the address they count against.
    bytes: usize,
    from: IpAddr,
    w: Writer,
    /// Listener ids whose monitor requests were forwarded here.
    subs: BTreeSet<String>,
}

struct Listener {
    id: String,
    subject: Subject,
    w: Writer,
}

#[derive(Default)]
struct State {
    next: u64,
    sources: BTreeMap<u64, Source>,
    /// Each finder's connection, and this server's address as that finder reaches it.
    finders: BTreeMap<u64, (Writer, IpAddr)>,
    adverts: BTreeMap<u64, Advert>,
    listeners: BTreeMap<u64, Listener>,
    /// What was refused lately to those connected.
    refused: Refusals,
}

impl State {
    /// Whether `more` bytes of a source from `from` find room in the list.
    fn source_fits(&self, from: IpAddr, more: usize) -> Result<(), &'static str> {
        room(
            self.sources.values().map(|s| (s.from, s.bytes)),
            (from, more),
            MAX_SOURCES_ADDRESS,
            "a source not listed: its address has too many",
            "a source not listed: the list is full",
        )
    }

    /// Whether `more` bytes of an advertisement from `from` find room in the list.
    fn advert_fits(&self, from: IpAddr, more: usize) -> Result<(), &'static str> {
        room(
            self.adverts.values().map(|a| (a.from, a.bytes)),
            (from, more),
            MAX_ADVERTS_ADDRESS,
            "a device not listed: its address has too many",
            "a device not listed: the list is full",
        )
    }
}

/// Whether `more` bytes from `from` fit beside those `held` (each with its address): at most
/// `each` from one address, [`MAX_LISTED`] in all.
fn room(
    held: impl Iterator<Item = (IpAddr, usize)>,
    (from, more): (IpAddr, usize),
    each: usize,
    address_full: &'static str,
    all_full: &'static str,
) -> Result<(), &'static str> {
    let (mut all, mut mine) = (more, more);
    for (a, n) in held {
        all += n;
        if a == from {
            mine += n;
        }
    }
    if mine > each {
        Err(address_full)
    } else if all > MAX_LISTED {
        Err(all_full)
    } else {
        Ok(())
    }
}

type Shared = Arc<Mutex<State>>;

fn send_plain(w: &Writer, xml: &str) {
    w.push(xml);
}

fn send_obf(w: &Writer, xml: &str) {
    w.push(&obfuscate(xml));
}

/// Sets `<address>` (a direct child) to the client's IP address.
fn fill_address(e: &mut Element, ip: IpAddr) {
    match e.children.iter_mut().find(|c| c.name == "address") {
        Some(a) => a.text = ip.to_string(),
        None => e
            .children
            .push(Element::new("address").with_text(&ip.to_string())),
    }
}

fn id_of(e: &Element, subject: Subject) -> String {
    e.child_text(&format!("{}_id", subject.tag())).to_owned()
}

/// Client connections served at once, in all and from one address (a machine running
/// many outputs and inputs, each with its own connections, stays well below). More are
/// closed at once.
const MAX_CONNECTIONS: usize = 1024;
const MAX_PER_ADDRESS: usize = 128;
/// Of those, the ones that stay for as long as they like (finders, sources, the receiver
/// protocol's), in all and from one address: the rest is kept for the connections of
/// machines on the site and for new ones. (Idle finders from a few addresses held every
/// place, and no machine could reach the site's authority.)
const MAX_LASTING: usize = 768;
const MAX_LASTING_ADDRESS: usize = 96;

/// How many connections [`serve_limited`] holds.
struct Limits {
    all: usize,
    each: usize,
    lasting: usize,
    lasting_each: usize,
}

const LIMITS: Limits = Limits {
    all: MAX_CONNECTIONS,
    each: MAX_PER_ADDRESS,
    lasting: MAX_LASTING,
    lasting_each: MAX_LASTING_ADDRESS,
};
/// A connection refused is said once in this long for each address and reason.
const SAY_EVERY: Duration = Duration::from_secs(60);
/// Addresses and reasons remembered for it at most; past them, nothing is said.
const SAY_MAX: usize = 1024;

/// The refusals said lately: by address and reason, when, and how many since (not said).
#[derive(Default)]
struct Refusals(BTreeMap<(IpAddr, &'static str), (Instant, u64)>);

impl Refusals {
    /// The line to log for what was refused to `ip` at `now` (`why`); `None`: said
    /// less than [`SAY_EVERY`] ago, only counted. An IPv6 address counts with its /64.
    fn line(&mut self, ip: IpAddr, why: &'static str, now: Instant) -> Option<String> {
        let ip = crate::access::limits::address_key(ip);
        let old = |at: Instant| now.saturating_duration_since(at) >= SAY_EVERY;
        let since = match self.0.get_mut(&(ip, why)) {
            Some((at, n)) if !old(*at) => {
                *n += 1;
                return None;
            }
            Some((_, n)) => *n,
            None => 0,
        };
        if self.0.len() >= SAY_MAX {
            self.0.retain(|_, (at, _)| !old(*at));
            if self.0.len() >= SAY_MAX {
                return None;
            }
        }
        self.0.insert((ip, why), (now, 0));
        let more = match since {
            0 => String::new(),
            n => format!(" ({n} more since the last time this was said)"),
        };
        Some(format!("discovery server: from {ip}: {why}{more}"))
    }

    /// Logs a refusal ([`Self::line`]).
    fn say(&mut self, ip: IpAddr, why: &'static str) {
        if let Some(l) = self.line(ip, why, Instant::now()) {
            crate::log::log(&l);
        }
    }
}

/// How long a new connection may take to say what it is.
const FIRST_MESSAGE: Duration = Duration::from_secs(10);
/// The first message's largest size: a hello, a query or a trust request.
const FIRST_MAX: usize = 64 << 10;
/// Advertisements one connection may make (NDI apps make one per device), and the
/// largest one kept.
const MAX_ADVERTS: usize = 64;
/// Adverts kept in all.
const MAX_ADVERTS_ALL: usize = 8192;
/// A full list sent to one connection at most this often.
const LIST_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_ADVERT_BYTES: usize = 16 << 10;
/// A source's largest size as text, and the sources' and advertisements' of one address
/// together. (Each was kept at any size, and a dozen large ones made the list longer than
/// what one client may have waiting ([`Outbox::MAX`]): every finder was then closed instead
/// of answered.)
const MAX_SOURCE_BYTES: usize = 4 << 10;
const MAX_SOURCES_ADDRESS: usize = 128 << 10;
const MAX_ADVERTS_ADDRESS: usize = 256 << 10;
/// The sources in all, and the advertisements in all: a list of them, obfuscated too (a
/// third longer), stays under [`Outbox::MAX`].
const MAX_LISTED: usize = 2 << 20;
/// A message after the first: how long one may take once begun, and its largest size from a
/// finder or a source (`<query/>` at most) and in the receiver protocol.
const NEXT_MESSAGE: Duration = Duration::from_secs(10);
const NEXT_MAX: usize = 4 << 10;
const NEXT_MAX_RECEIVER: usize = 64 << 10;

/// Runs the server on `listener` until the process ends.
pub fn serve(listener: TcpListener) -> io::Result<()> {
    serve_with(
        listener,
        Trust::None,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

/// Where trust connections (§E.10.2) go.
#[derive(Clone)]
pub enum Trust {
    /// Nowhere: closed (devices fall back, §E.10.3).
    None,
    /// Handed on: the connection and its hello (as read, without the NUL), e.g. through
    /// the site link to the main site's authority (idn-node.md §N.14.2).
    Relay(Arc<dyn Fn(TcpStream, Vec<u8>) + Send + Sync>),
}

/// Runs the server, with site trust as `trust` says, until `stop`.
pub fn serve_with(
    listener: TcpListener,
    trust: Trust,
    stop: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    serve_limited(listener, trust, stop, LIMITS)
}

fn serve_limited(
    listener: TcpListener,
    trust: Trust,
    stop: &std::sync::atomic::AtomicBool,
    limits: Limits,
) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    let state: Shared = Arc::default();
    // Counted by address as the web server counts them (IPv6 by its /64: one host has
    // many addresses there).
    let clients = ConnSlots::new(limits.all, limits.each);
    let lasting = ConnSlots::new(limits.lasting, limits.lasting_each);
    // The connections open, so that stopping closes them too (a server stopped in a
    // process that goes on — a test, a restored Site Manager — would else keep serving
    // its sessions).
    let open: Arc<Mutex<BTreeMap<u64, TcpStream>>> = Arc::default();
    let mut next_conn = 0u64;
    let mut refused = Refusals::default();
    listener.set_nonblocking(true)?;
    while !stop.load(Ordering::Relaxed) {
        let Some((conn, ip)) = idn_common::net::accept_or_wait(&listener).map(|(c, a)| (c, a.ip()))
        else {
            continue;
        };
        let _ = conn.set_nonblocking(false);
        // Notice peers that vanish without closing (sleep, power loss), so their sources
        // and devices are removed instead of listed forever.
        crate::transport::keepalive(&conn, Duration::from_secs(10));
        // (Also with something on its way to them: no keepalive probe goes out then.)
        crate::transport::user_timeout(&conn, Duration::from_secs(13));
        // Over the caps: dropped (closed), and said: a site's machines behind one address
        // lost their sources with no reason given.
        let slot = match clients.take_with(ip, usize::MAX, usize::MAX) {
            Ok(slot) => slot,
            Err(full) => {
                refused.say(ip, too_many(full));
                continue;
            }
        };
        next_conn += 1;
        let key = next_conn;
        if let Ok(c) = conn.try_clone() {
            open.lock_ok().insert(key, c);
        }
        let (state, trust, open2) = (state.clone(), trust.clone(), open.clone());
        let lasting = lasting.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            // Counted out as the thread ends.
            let _slot = slot;
            let _ = handle(conn, state, trust, &lasting);
            open2.lock_ok().remove(&key);
        });
        if spawned.is_err() {
            // Out of threads: refuse this client, keep serving the others. (Its slot went
            // with the thread that didn't start.)
            open.lock_ok().remove(&key);
            refused.say(
                ip,
                "a connection refused: no thread could be started for it",
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    for (_, c) in std::mem::take(&mut *open.lock_ok()) {
        let _ = c.shutdown(std::net::Shutdown::Both);
    }
    Ok(())
}

/// Why a connection over the caps was refused.
fn too_many(full: Full) -> &'static str {
    match full {
        Full::All => "a connection refused: too many in all",
        Full::Address => "a connection refused: too many from that address",
    }
}

fn handle(conn: TcpStream, state: Shared, trust: Trust, lasting: &ConnSlots) -> io::Result<()> {
    let peer = conn.peer_addr()?;
    let here = conn.local_addr()?.ip();
    let raw = conn.try_clone()?;
    let mut r = MsgReader::new(conn);
    let id = {
        let mut s = state.lock_ok();
        s.next += 1;
        s.next
    };
    let Some(first) = r.read_first(FIRST_MESSAGE, FIRST_MAX)? else {
        return Ok(());
    };
    let first = String::from_utf8_lossy(&first).into_owned();
    // Site trust (§E.10.2). The device waits for the answer, so nothing beyond the hello
    // is buffered. Without an authority, close: the device falls back (§E.10.3).
    if first.trim_start().starts_with("<idn_trust") {
        match trust {
            Trust::Relay(f) => f(raw, first.into_bytes()),
            Trust::None => {}
        }
        return Ok(());
    }
    // Any other stays as long as it likes: a place among those.
    let _place = match lasting.take_with(peer.ip(), usize::MAX, usize::MAX) {
        Ok(p) => p,
        Err(full) => {
            state.lock_ok().refused.say(peer.ip(), too_many(full));
            return Ok(());
        }
    };
    let w = Outbox::start(&raw)?;
    let r2 = dispatch(id, peer, here, &first, &w, &mut r, &state);
    w.finish();
    r2
}

fn dispatch(
    id: u64,
    peer: SocketAddr,
    here: IpAddr,
    first: &str,
    w: &Writer,
    r: &mut MsgReader<TcpStream>,
    state: &Shared,
) -> io::Result<()> {
    let parts = xml::parse_fragment(first).unwrap_or_default();
    let names: Vec<&str> = parts.iter().map(|e| e.name.as_str()).collect();
    match names.as_slice() {
        ["query"] => finder(id, here, w, r, state),
        ["source"] => source(id, peer, parts.into_iter().next().unwrap(), r, state),
        [
            "query",
            subj @ ("receiver" | "source"),
            role @ ("advertiser" | "listener"),
        ] => {
            let subject = if *subj == "receiver" {
                Subject::Receiver
            } else {
                Subject::Source
            };
            receiver_protocol(id, peer, subject, *role == "listener", w, r, state)
        }
        _ => Ok(()),
    }
}

fn sources_xml(s: &State, here: IpAddr) -> String {
    let mut all = Element::new("sources");
    all.children
        .extend(s.sources.values().map(|x| as_seen_from(&x.e, here)));
    all.to_xml()
}

/// A source registered from this server's own machine (over loopback) as a finder on
/// another machine must reach it: at this server's address on that finder's side (it was
/// listed at 127.0.0.1 to every machine).
fn as_seen_from(e: &Element, here: IpAddr) -> Element {
    let mut e = e.clone();
    let local = e
        .child_text("address")
        .trim()
        .parse::<IpAddr>()
        .is_ok_and(|a| a.is_loopback());
    if local && !here.is_loopback() {
        fill_address(&mut e, here);
    }
    e
}

fn finder(
    id: u64,
    here: IpAddr,
    w: &Writer,
    r: &mut MsgReader<TcpStream>,
    state: &Shared,
) -> io::Result<()> {
    {
        let mut s = state.lock_ok();
        send_plain(w, &sources_xml(&s, here));
        s.finders.insert(id, (w.clone(), here));
    }
    // Further `<query/>` messages get the list again. A read error ends the finder like
    // a close does (returning early with `?` left it registered).
    // (At most one full list a second a connection: each was built from every advert
    // under the server's one lock, a 9-byte query in a loop stalling every client; bug
    // run 2026-11-25.)
    let mut listed = std::time::Instant::now();
    while let Some(m) = r.read_next(NEXT_MESSAGE, NEXT_MAX).unwrap_or(None) {
        if m.as_slice() == b"<query/>" && listed.elapsed() >= LIST_EVERY {
            listed = std::time::Instant::now();
            send_plain(w, &sources_xml(&state.lock_ok(), here));
        }
    }
    state.lock_ok().finders.remove(&id);
    Ok(())
}

fn source(
    id: u64,
    peer: SocketAddr,
    mut e: Element,
    r: &mut MsgReader<TcpStream>,
    state: &Shared,
) -> io::Result<()> {
    let broadcast = |s: &State, tag: &str, e: &Element| {
        for (f, here) in s.finders.values() {
            let msg = Element::new(tag)
                .with_child(as_seen_from(e, *here))
                .to_xml();
            send_plain(f, &msg);
        }
    };
    fill_address(&mut e, peer.ip());
    let (bytes, from) = (e.to_xml().len(), address_key(peer.ip()));
    {
        let mut s = state.lock_ok();
        // One that can't be listed is closed: its program is not left believing it is.
        let fits = match bytes > MAX_SOURCE_BYTES {
            true => Err("a source not listed: it is too long"),
            false => s.source_fits(from, bytes),
        };
        if let Err(why) = fits {
            s.refused.say(peer.ip(), why);
            return Ok(());
        }
        broadcast(&s, "add_source", &e);
        s.sources.insert(id, Source { e, bytes, from });
    }
    // The registration lasts while the connection is open (§8.2.1).
    while r
        .read_next(NEXT_MESSAGE, NEXT_MAX)
        .unwrap_or(None)
        .is_some()
    {}
    let mut s = state.lock_ok();
    if let Some(x) = s.sources.remove(&id) {
        broadcast(&s, "remove_source", &x.e);
    }
    Ok(())
}

fn receiver_protocol(
    id: u64,
    peer: SocketAddr,
    subject: Subject,
    is_listener: bool,
    w: &Writer,
    r: &mut MsgReader<TcpStream>,
    state: &Shared,
) -> io::Result<()> {
    let tag = subject.tag();
    if is_listener {
        // A fresh random token of 63 letters and digits per listener connection (§8.3.2);
        // NDI 6.3 listeners close the connection on other lengths.
        const ALNUM: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let lid: String = crate::random::secure_random::<63>()
            .iter()
            .map(|b| ALNUM[*b as usize % 62] as char)
            .collect();
        send_obf(w, &format!("<compatible/><listener_id>{lid}</listener_id>"));
        state.lock_ok().listeners.insert(
            id,
            Listener {
                id: lid,
                subject,
                w: w.clone(),
            },
        );
    } else {
        send_obf(w, "<compatible/>");
        state.lock_ok().adverts.insert(
            id,
            Advert {
                subject,
                items: Vec::new(),
                bytes: 0,
                from: address_key(peer.ip()),
                w: w.clone(),
                subs: BTreeSet::new(),
            },
        );
    }
    let mut listed: Option<std::time::Instant> = None;
    while let Some(m) = r.read_next(NEXT_MESSAGE, NEXT_MAX_RECEIVER).unwrap_or(None) {
        let Some(text) = deobfuscate(&m) else {
            continue;
        };
        let Some(msgs) = xml::parse_fragment(&text) else {
            continue;
        };
        for mut e in msgs {
            let mut s = state.lock_ok();
            if !is_listener {
                if e.name == tag {
                    fill_address(&mut e, peer.ip());
                    let key = id_of(&e, subject);
                    let total_adverts: usize = s.adverts.values().map(|a| a.items.len()).sum();
                    let a = &s.adverts[&id];
                    // The first advertisement per id stands, as with the NDI 6.3 server
                    // (§8.3.9); a new one is pushed bare to that type's listeners.
                    if a.items.iter().any(|x| id_of(x, subject) == key) {
                        continue;
                    }
                    let xml = e.to_xml();
                    if a.items.len() >= MAX_ADVERTS || xml.len() > MAX_ADVERT_BYTES {
                        continue;
                    }
                    // (And in all: per connection only, the adverts reached a gigabyte.)
                    if total_adverts >= MAX_ADVERTS_ALL {
                        continue;
                    }
                    if let Err(why) = s.advert_fits(a.from, xml.len()) {
                        s.refused.say(peer.ip(), why);
                        continue;
                    }
                    let a = s.adverts.get_mut(&id).unwrap();
                    a.bytes += xml.len();
                    a.items.push(e);
                    for l in s.listeners.values().filter(|l| l.subject == subject) {
                        send_obf(&l.w, &xml);
                    }
                } else if e.name == "monitor_events" {
                    // Route to the listener named inside (§8.3.6): only about the devices
                    // this connection advertises (any client told the
                    // Site Manager's monitor anything about any device, real ones too).
                    let own: Vec<String> = s
                        .adverts
                        .get(&id)
                        .map(|a| a.items.iter().map(|x| id_of(x, subject)).collect())
                        .unwrap_or_default();
                    let all_own = e.children_named("listener").all(|l| {
                        l.children
                            .iter()
                            .all(|d| d.attr("id").is_none_or(|i| own.iter().any(|o| o == i)))
                    });
                    if all_own
                        && let Some(lid) = e.child("listener").and_then(|l| l.attr("id"))
                        && let Some(l) = s.listeners.values().find(|l| l.id == lid)
                    {
                        send_obf(&l.w, &e.to_xml());
                    }
                }
                continue;
            }
            let my_lid = s.listeners[&id].id.clone();
            match e.name.as_str() {
                n if n == format!("query_{tag}s")
                    && listed.is_none_or(|t| t.elapsed() >= LIST_EVERY) =>
                {
                    listed = Some(std::time::Instant::now());
                    let mut all = Element::new(&format!("{tag}s"));
                    for a in s.adverts.values().filter(|a| a.subject == subject) {
                        all.children.extend(a.items.iter().cloned());
                    }
                    send_obf(w, &all.to_xml());
                    send_obf(
                        w,
                        &format!(
                            "<monitor_events><events_type>{tag}</events_type></monitor_events>"
                        ),
                    );
                }
                "control_receiver" | "monitor_request" => {
                    let target = id_of(&e, subject);
                    if e.name == "monitor_request" {
                        match e.children.iter_mut().find(|c| c.name == "listener_id") {
                            Some(l) => l.text = my_lid.clone(),
                            None => e
                                .children
                                .push(Element::new("listener_id").with_text(&my_lid)),
                        }
                    }
                    let xml = e.to_xml();
                    let is_monitor = e.name == "monitor_request";
                    // To every connection holding the id: a device that reconnected with
                    // the same ids (§8.3.9) is on the newer one while the older, dead one
                    // is not yet noticed gone.
                    for a in s.adverts.values_mut().filter(|a| {
                        a.subject == subject && a.items.iter().any(|x| id_of(x, subject) == target)
                    }) {
                        send_obf(&a.w, &xml);
                        if is_monitor {
                            a.subs.insert(my_lid.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut s = state.lock_ok();
    if is_listener {
        if let Some(l) = s.listeners.remove(&id) {
            for a in s.adverts.values_mut() {
                if a.subs.remove(&l.id) {
                    send_obf(
                        &a.w,
                        &format!("<remove_listener>{}</remove_listener>", l.id),
                    );
                }
            }
        }
    } else if let Some(mut a) = s.adverts.remove(&id) {
        // Listeners of that type get the advertisements back in a removal (§8.3.8). Ids
        // another connection still advertises (the device reconnected) stay listed.
        let subj = a.subject;
        a.items.retain(|x| {
            let k = id_of(x, subj);
            !s.adverts
                .values()
                .any(|o| o.subject == subj && o.items.iter().any(|y| id_of(y, subj) == k))
        });
        if !a.items.is_empty() {
            let mut gone = Element::new(&format!("remove_{tag}s"));
            gone.children = a.items;
            let xml = gone.to_xml();
            for l in s.listeners.values().filter(|l| l.subject == a.subject) {
                send_obf(&l.w, &xml);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source registered over loopback is listed at the server's address to finders on
    /// other machines, and as it is to finders on this one.
    #[test]
    fn local_sources_get_the_servers_address() {
        let mut e = Element::new("source").with_child(Element::new("name").with_text("A"));
        fill_address(&mut e, "127.0.0.1".parse().unwrap());
        let lan: IpAddr = "10.0.0.5".parse().unwrap();
        assert_eq!(as_seen_from(&e, lan).child_text("address"), "10.0.0.5");
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(as_seen_from(&e, lo).child_text("address"), "127.0.0.1");
        let mut far = e.clone();
        fill_address(&mut far, "10.0.0.9".parse().unwrap());
        assert_eq!(as_seen_from(&far, lan).child_text("address"), "10.0.0.9");
    }
    use std::io::Read;

    fn send(s: &mut TcpStream, xml: &str) {
        s.write_all(xml.as_bytes()).unwrap();
        s.write_all(&[0]).unwrap();
    }

    #[test]
    fn a_client_that_stops_reading_does_not_stall_the_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || serve(l));
        let pad = "x".repeat(1000);
        let mut regs = Vec::new();
        for i in 0..50 {
            let mut s = TcpStream::connect(addr).unwrap();
            send(&mut s, &format!("<source><name>S{i} {pad}</name></source>"));
            regs.push(s);
        }
        std::thread::sleep(Duration::from_millis(200));
        // A finder that keeps asking for the ~50 kB list and never reads the answers:
        // about 50 MB, far more than socket buffers hold.
        let mut stalled = TcpStream::connect(addr).unwrap();
        for _ in 0..1000 {
            if stalled.write_all(b"<query/>\0").is_err() {
                break; // disconnected by the server
            }
        }
        std::thread::sleep(Duration::from_millis(500));
        // Others are still served promptly: a new source registers and a new finder
        // gets the full list.
        let t = std::time::Instant::now();
        let mut late = TcpStream::connect(addr).unwrap();
        send(&mut late, "<source><name>Late</name></source>");
        // Asked until the late source is listed (a single query after a fixed 100 ms
        // sometimes came before the registration was handled, under load).
        let names = loop {
            let mut f = TcpStream::connect(addr).unwrap();
            f.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            send(&mut f, "<query/>");
            let mut list = Vec::new();
            let mut b = [0u8; 65536];
            while !list.ends_with(&[0]) {
                let n = f.read(&mut b).expect("server answers");
                assert!(n > 0, "connection closed");
                list.extend_from_slice(&b[..n]);
            }
            let n = list.windows(5).filter(|w| w == b"<name").count();
            if n == 51 || t.elapsed() >= Duration::from_secs(3) {
                break n;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(names, 51);
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "answered in {:?}",
            t.elapsed()
        );
        // The stalled finder was cut off rather than buffered without limit.
        stalled
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut sink = vec![0u8; 1 << 20];
        let mut total = 0;
        while let Ok(n) = stalled.read(&mut sink) {
            if n == 0 {
                break;
            }
            total += n;
        }
        assert!(total < 20_000_000, "stalled finder got {total} bytes");
    }

    /// A device that reconnects with the same ids before its old connection is noticed
    /// gone gets the requests for them, and they are not removed when the old one closes.
    #[test]
    fn a_reconnected_device_keeps_its_ids() {
        use super::super::ds::{Role, Session};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || serve(l));
        let t = Duration::from_secs(3);
        let rid = || Element::new("receiver_id").with_text("RX1");
        let advertise = || {
            let mut a = Session::connect(addr, Subject::Receiver, Role::Advertiser, t).unwrap();
            a.send(&Element::new("receiver").with_child(rid())).unwrap();
            a
        };
        let mut listener = Session::connect(addr, Subject::Receiver, Role::Listener, t).unwrap();
        let old = advertise();
        std::thread::sleep(Duration::from_millis(200));
        let mut new = advertise();
        std::thread::sleep(Duration::from_millis(200));
        listener
            .send(&Element::new("control_receiver").with_child(rid()))
            .unwrap();
        new.set_timeout(Some(t)).unwrap();
        let got = new.recv().expect("the newer connection gets the request");
        assert!(got.unwrap().iter().any(|e| e.name == "control_receiver"));
        drop(old);
        listener
            .set_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let heard: Vec<Element> = std::iter::from_fn(|| listener.recv().ok().flatten())
            .flatten()
            .collect();
        assert!(
            !heard.iter().any(|m| m.name == "remove_receivers"),
            "still advertised on the newer connection"
        );
    }

    /// A connection to `port` from this loopback address.
    fn from(ip: &str, port: u16) -> TcpStream {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        s.bind(&format!("{ip}:0").parse::<SocketAddr>().unwrap().into())
            .unwrap();
        s.connect(
            &format!("127.0.0.1:{port}")
                .parse::<SocketAddr>()
                .unwrap()
                .into(),
        )
        .unwrap();
        let s = TcpStream::from(s);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    /// A finder's first answer as text; empty: closed instead.
    fn list_to(ip: &str, port: u16) -> String {
        let mut f = from(ip, port);
        send(&mut f, "<query/>");
        let (mut list, mut b) = (Vec::new(), [0u8; 65536]);
        while !list.ends_with(&[0]) {
            match f.read(&mut b) {
                Ok(n) if n > 0 => list.extend_from_slice(&b[..n]),
                _ => return String::new(),
            }
        }
        String::from_utf8(list).unwrap()
    }

    /// One host's huge sources don't take the list from everybody else, nor do its many
    /// small ones.
    #[test]
    fn one_hosts_sources_do_not_empty_the_list() {
        let l = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || serve(l));
        // (Six times as long once written as text.)
        let huge = "\"".repeat(60_000);
        let mut held = Vec::new();
        for _ in 0..12 {
            let mut s = from("127.0.0.1", port);
            send(&mut s, &format!("<source><name>{huge}</name></source>"));
            held.push(s);
        }
        let pad = "x".repeat(3000);
        for i in 0..60 {
            let mut s = from("127.0.0.1", port);
            send(
                &mut s,
                &format!("<source><name>Bad {i} {pad}</name></source>"),
            );
            held.push(s);
        }
        let mut real = from("127.0.0.2", port);
        send(&mut real, "<source><name>Stage</name></source>");
        let end = Instant::now() + Duration::from_secs(5);
        let list = loop {
            let list = list_to("127.0.0.3", port);
            if list.contains("Stage") || Instant::now() > end {
                break list;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(list.contains("Stage"), "{} bytes", list.len());
        assert!(!list.contains("&quot;"), "the huge ones aren't listed");
        assert!(list.len() < MAX_SOURCES_ADDRESS + 1000, "{}", list.len());
    }

    /// The same for the devices of the receiver protocol: what one address may have listed,
    /// and what all may, leaves the list short enough to be sent.
    #[test]
    fn the_lists_are_bounded_by_address_and_in_all() {
        let ip = |n: u8| IpAddr::from([192, 0, 2, n]);
        let held: Vec<(IpAddr, usize)> = (0..7).map(|n| (ip(n), MAX_ADVERTS_ADDRESS)).collect();
        let fits = |from: IpAddr, more: usize| {
            room(
                held.iter().copied(),
                (from, more),
                MAX_ADVERTS_ADDRESS,
                "address",
                "all",
            )
        };
        assert_eq!(fits(ip(0), 1), Err("address"));
        assert_eq!(fits(ip(9), MAX_ADVERTS_ADDRESS), Ok(()));
        assert_eq!(fits(ip(9), MAX_ADVERTS_ADDRESS + 1), Err("address"));
        let full: Vec<_> = (0..8).map(|n| (ip(n), MAX_ADVERTS_ADDRESS)).collect();
        let more = room(
            full.into_iter(),
            (ip(9), 1),
            MAX_ADVERTS_ADDRESS,
            "address",
            "all",
        );
        assert_eq!(more, Err("all"));
        // (Obfuscated, a third longer.)
        const { assert!(MAX_LISTED / 3 * 4 + 1024 < Outbox::MAX) };
    }

    /// One address fills only its own share of the receiver protocol's list.
    #[test]
    fn one_hosts_devices_do_not_empty_the_list() {
        use super::super::ds::{Role, Session};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || serve(l));
        let t = Duration::from_secs(5);
        let name = "x".repeat(MAX_ADVERT_BYTES - 1000);
        let mut held = Vec::new();
        for c in 0..2 {
            let mut a = Session::connect(addr, Subject::Receiver, Role::Advertiser, t).unwrap();
            for i in 0..20 {
                let id = Element::new("receiver_id").with_text(&format!("RX{c}-{i}"));
                let name = Element::new("name").with_text(&name);
                let e = Element::new("receiver").with_child(id).with_child(name);
                a.send(&e).unwrap();
            }
            held.push(a);
        }
        std::thread::sleep(Duration::from_millis(500));
        let mut monitor = Session::connect(addr, Subject::Receiver, Role::Listener, t).unwrap();
        monitor.send(&Element::new("query_receivers")).unwrap();
        let got = heard(&mut monitor);
        let all = got.iter().find(|e| e.name == "receivers").expect("a list");
        let n = all.children.len();
        assert!(n >= 10 && n * name.len() <= MAX_ADVERTS_ADDRESS, "{n}");
    }

    /// Idle finders from many addresses leave room for the site's own connections; those
    /// that end give their places back.
    #[test]
    fn idle_finders_leave_room_for_trust_connections() {
        let l = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let trust = Trust::Relay(Arc::new(|mut s: TcpStream, _: Vec<u8>| {
            let _ = s.write_all(b"yes");
        }));
        std::thread::spawn(move || {
            let limits = Limits {
                all: 16,
                each: 4,
                lasting: 8,
                lasting_each: 3,
            };
            serve_limited(l, trust, &std::sync::atomic::AtomicBool::new(false), limits)
        });
        let mut b = [0u8; 256];
        let mut held = Vec::new();
        for n in 1..=8 {
            for _ in 0..4 {
                let mut f = from(&format!("127.0.0.{n}"), port);
                let _ = f.write_all(b"<query/>\0");
                // Answered, or closed for want of a place.
                if matches!(f.read(&mut b), Ok(n) if n > 0) {
                    held.push(f);
                }
            }
        }
        assert_eq!(held.len(), 8);
        let mut d = from("127.0.0.9", port);
        send(&mut d, "<idn_trust version=\"2\"/>");
        assert_eq!(d.read(&mut b).unwrap(), 3);
        held.clear();
        let end = Instant::now() + Duration::from_secs(5);
        while list_to("127.0.0.9", port).is_empty() {
            assert!(Instant::now() < end, "the places come back");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A message that never ends is cut off, by its size (what is kept of one was 4 MiB) and
    /// by its time.
    #[test]
    fn a_message_without_an_end_closes_the_connection() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || serve(l));
        let mut f = from("127.0.0.1", port);
        send(&mut f, "<query/>");
        let mut b = [0u8; 256];
        assert!(f.read(&mut b).unwrap() > 0);
        let _ = f.write_all(&[b'x'; 100_000]);
        // (Closed at once: a read that only waited would take the 5 s of its timeout.)
        let t = Instant::now();
        assert!(!matches!(f.read(&mut b), Ok(n) if n > 0));
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        // By its time: silence is fine, a message begun is not.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let mut r = MsgReader::new(l.accept().unwrap().0);
        let within = Duration::from_millis(300);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(within * 2);
            c.write_all(b"<query/>\0<que").unwrap();
            c
        });
        assert_eq!(r.read_next(within, 100).unwrap().unwrap(), b"<query/>");
        let t = Instant::now();
        assert!(r.read_next(within, 100).is_err());
        assert!(t.elapsed() < Duration::from_secs(5));
        drop(writer.join().unwrap());
    }

    #[test]
    fn a_refusal_is_said_once_a_minute() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let (all, one) = (too_many(Full::All), too_many(Full::Address));
        let t = Instant::now();
        let mut r = Refusals::default();
        let l = r.line(ip("192.0.2.7"), one, t).unwrap();
        assert!(l.contains("192.0.2.7") && l.ends_with(one), "{l}");
        assert!(r.line(ip("192.0.2.7"), one, t).is_none());
        assert!(r.line(ip("192.0.2.7"), one, t + SAY_EVERY / 2).is_none());
        // Another reason, another address: their own.
        assert!(r.line(ip("192.0.2.7"), all, t).is_some());
        assert!(r.line(ip("2001:db8::1"), one, t).is_some());
        assert!(r.line(ip("2001:db8::2"), one, t).is_none(), "the same /64");
        // A minute on: said again, with how many weren't.
        let l = r.line(ip("192.0.2.7"), one, t + SAY_EVERY).unwrap();
        assert!(l.contains("2 more"), "{l}");
        let l = r.line(ip("192.0.2.7"), one, t + SAY_EVERY * 2).unwrap();
        assert!(l.ends_with(one), "{l}");
        // Remembered for so many at most.
        let mut r = Refusals::default();
        let said = (0..SAY_MAX as u32 + 5)
            .filter(|n| {
                let a = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + n));
                r.line(a, one, t).is_some()
            })
            .count();
        assert_eq!(said, SAY_MAX);
        assert!(r.line(ip("192.0.2.7"), one, t + SAY_EVERY).is_some());
    }

    #[test]
    fn one_address_cannot_take_every_connection() {
        let l = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || serve(l));
        let from = |ip: &str| from(ip, port);
        let held: Vec<_> = (0..MAX_PER_ADDRESS).map(|_| from("127.0.0.1")).collect();
        std::thread::sleep(Duration::from_millis(300));
        let mut over = from("127.0.0.1");
        over.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert!(
            matches!(over.read(&mut [0u8; 16]), Ok(0) | Err(_)),
            "closed at once"
        );
        // Another host is still served.
        let mut other = from("127.0.0.2");
        other
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        send(&mut other, "<query/>");
        let mut b = [0u8; 256];
        assert!(other.read(&mut b).unwrap() > 0);
        drop(held);
    }

    /// Messages heard within half a second.
    fn heard(s: &mut super::super::ds::Session) -> Vec<Element> {
        s.set_timeout(Some(Duration::from_millis(500))).unwrap();
        std::iter::from_fn(|| s.recv().ok().flatten())
            .flatten()
            .collect()
    }

    /// A device is told of by the connection that advertises it, no other: anyone could
    /// otherwise show a monitor any state of any device. A listener's monitor request goes
    /// on under its own id, whatever id it names.
    #[test]
    fn monitor_messages_are_only_about_and_from_ones_own() {
        use super::super::ds::{Role, Session};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || serve(l));
        let t = Duration::from_secs(5);
        let connect = |role| Session::connect(addr, Subject::Receiver, role, t).unwrap();
        let mut monitor = connect(Role::Listener);
        let lid = monitor.listener_id.clone().unwrap();
        // (Registered just after its greeting.)
        assert!(heard(&mut monitor).is_empty());
        let mut real = connect(Role::Advertiser);
        let mut other = connect(Role::Advertiser);
        for (s, id) in [(&mut real, "RX1"), (&mut other, "RX2")] {
            let id = Element::new("receiver_id").with_text(id);
            s.send(&Element::new("receiver").with_child(id)).unwrap();
        }
        let listed = heard(&mut monitor);
        assert_eq!(listed.iter().filter(|e| e.name == "receiver").count(), 2);
        let events = |ids: &[&str]| {
            let mut to = Element::new("listener").with_attr("id", &lid);
            for id in ids {
                to = to.with_child(Element::new("receiver").with_attr("id", id));
            }
            Element::new("monitor_events").with_child(to)
        };
        // Another's device, alone and hidden behind one's own; then one's own.
        other.send(&events(&["RX1"])).unwrap();
        other.send(&events(&["RX2", "RX1"])).unwrap();
        other.send(&events(&["RX2"])).unwrap();
        let got = heard(&mut monitor);
        let told: Vec<&Element> = got.iter().filter(|e| e.name == "monitor_events").collect();
        assert_eq!(told.len(), 1, "{told:?}");
        let about = &told[0].child("listener").unwrap().children;
        assert_eq!(about.len(), 1);
        assert_eq!(about[0].attr("id"), Some("RX2"));
        // A request naming another listener.
        let mut second = connect(Role::Listener);
        let ask = Element::new("monitor_request")
            .with_child(Element::new("receiver_id").with_text("RX1"))
            .with_child(Element::new("listener_id").with_text(&lid));
        second.send(&ask).unwrap();
        let got = heard(&mut real);
        let asked = got.iter().find(|e| e.name == "monitor_request").unwrap();
        assert_eq!(
            asked.child_text("listener_id"),
            second.listener_id.as_deref().unwrap()
        );
    }

    /// One connection's adverts are kept up to a number and a size.
    #[test]
    fn a_connections_adverts_are_bounded() {
        use super::super::ds::{Role, Session};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || serve(l));
        let t = Duration::from_secs(5);
        let advert = |id: &str, name: &str| {
            Element::new("receiver")
                .with_child(Element::new("receiver_id").with_text(id))
                .with_child(Element::new("name").with_text(name))
        };
        let mut monitor = Session::connect(addr, Subject::Receiver, Role::Listener, t).unwrap();
        // (Registered just after its greeting.)
        assert!(heard(&mut monitor).is_empty());
        let mut a = Session::connect(addr, Subject::Receiver, Role::Advertiser, t).unwrap();
        a.send(&advert("large", &"x".repeat(MAX_ADVERT_BYTES)))
            .unwrap();
        for i in 0..MAX_ADVERTS + 3 {
            a.send(&advert(&format!("RX{i}"), "x")).unwrap();
        }
        let ids: Vec<String> = heard(&mut monitor)
            .iter()
            .filter(|e| e.name == "receiver")
            .map(|e| e.child_text("receiver_id").to_owned())
            .collect();
        let want: Vec<String> = (0..64).map(|i| format!("RX{i}")).collect();
        assert_eq!(ids, want);
    }
}
