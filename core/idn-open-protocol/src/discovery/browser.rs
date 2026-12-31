//! The live source list ([`Browser`]), its change events, and one-off searches.

use super::dns::{RData, TYPE_PTR, name, name_eq};
use super::mdns::{MdnsQuerier, preferred_interface};
use super::*;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// A change in the set of visible sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceEvent {
    /// A source appeared.
    Added(Source),
    /// A known source (same name) changed address, port, groups or features.
    Changed(Source),
    /// A source went away. Sources that stop cleanly disappear at once; sources that
    /// vanish without notice (power loss) after about 20 seconds.
    Removed(Source),
}

/// What a queued change event says about its item.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Added,
    Changed,
    Removed,
}

/// Change events ([`SourceEvent`], [`DeviceEvent`]) as queued for an application.
pub(crate) trait ChangeEvent: Sized {
    type Key: PartialEq;
    fn key(&self) -> Self::Key;
    fn change(&self) -> Change;
    /// The same item, reported as `c`.
    fn into_change(self, c: Change) -> Self;
}

/// Changes queued at most, as a last resort (merging keeps the queue as small as the
/// list itself).
const MAX_QUEUED_CHANGES: usize = 4096;

/// Queues `e`, merged with an unread event for the same item: the queue never holds two
/// for one item, so it doesn't grow while the application isn't reading (a UI that
/// polls [`Browser::sources`] instead of calling `recv`). The merged event says what
/// the application needs to catch up: added then changed is added (with the new
/// values), added then removed is nothing, removed then added is changed.
pub(crate) fn queue_change<E: ChangeEvent>(q: &mut std::collections::VecDeque<E>, e: E) {
    let k = e.key();
    let merged = match q.iter().position(|x| x.key() == k) {
        None => Some(e),
        Some(i) => {
            let old = q.remove(i).expect("found above").change();
            match (old, e.change()) {
                (Change::Added, Change::Removed) => None,
                (Change::Added, _) => Some(e.into_change(Change::Added)),
                (_, Change::Removed) => Some(e),
                _ => Some(e.into_change(Change::Changed)),
            }
        }
    };
    q.extend(merged);
    while q.len() > MAX_QUEUED_CHANGES {
        q.pop_front();
    }
}

impl ChangeEvent for SourceEvent {
    type Key = String;
    fn key(&self) -> String {
        let (SourceEvent::Added(s) | SourceEvent::Changed(s) | SourceEvent::Removed(s)) = self;
        s.name.to_lowercase()
    }
    fn change(&self) -> Change {
        match self {
            SourceEvent::Added(_) => Change::Added,
            SourceEvent::Changed(_) => Change::Changed,
            SourceEvent::Removed(_) => Change::Removed,
        }
    }
    fn into_change(self, c: Change) -> Self {
        let (SourceEvent::Added(s) | SourceEvent::Changed(s) | SourceEvent::Removed(s)) = self;
        match c {
            Change::Added => SourceEvent::Added(s),
            Change::Changed => SourceEvent::Changed(s),
            Change::Removed => SourceEvent::Removed(s),
        }
    }
}

/// Settings for [`Browser::start`]. The default searches all interfaces with mDNS.
#[derive(Debug, Clone, Default)]
pub struct BrowserConfig {
    /// The IPv4 address of the network interface to search on. `None`: all interfaces.
    pub interface: Option<Ipv4Addr>,
    /// Use this Discovery Server (`host` or `host:port`) instead of mDNS.
    pub discovery_server: Option<String>,
    /// The program's encryption, as its outputs and inputs have it. With the IDN Node's
    /// membership in it and no `discovery_server`, the Node's Discovery Server is used, and
    /// followed as it changes, comes and goes (none: mDNS). The list never goes empty over
    /// such a change: what was in it stays until the new way of looking has answered, and
    /// then up to 20 seconds more unless found there.
    pub secure: Option<crate::secure::SecureConfig>,
}

/// A live source list for applications. It keeps a current list ([`sources`]) and
/// reports changes ([`recv`]) from a background thread until dropped.
///
/// [`sources`]: Browser::sources
/// [`recv`]: Browser::recv
pub struct Browser {
    list: Arc<Mutex<BTreeMap<String, Source>>>,
    events: Arc<(
        Mutex<std::collections::VecDeque<SourceEvent>>,
        std::sync::Condvar,
    )>,
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
}

/// The browser for `cfg` this process shares: one per interface and Discovery Server (the
/// program's own, or the one followed), started by the first that asks and ended with the last that holds it. The switcher, the
/// mixer, the routers, the listening page and the site link each started their own,
/// browsing the same network several times over.
pub fn shared(cfg: BrowserConfig) -> io::Result<Arc<Browser>> {
    // (The address followed by where it is kept: its browser holds it, so no other takes its
    // place while that one lives.)
    type Key = (Option<Ipv4Addr>, Option<String>, Option<usize>);
    static SHARED: Mutex<BTreeMap<Key, std::sync::Weak<Browser>>> = Mutex::new(BTreeMap::new());
    let own = cfg.discovery_server.clone();
    let followed = match own {
        Some(_) => None,
        None => node_address(cfg.secure.as_ref()).map(|a| Arc::as_ptr(&a) as usize),
    };
    let key = (cfg.interface, own, followed);
    if let Some(b) = SHARED
        .lock_ok()
        .get(&key)
        .and_then(std::sync::Weak::upgrade)
    {
        return Ok(b);
    }
    // Started outside the lock: a Discovery Server's name looked up slowly held up every
    // other browser's start. Two that start at once: the first kept.
    let b = Arc::new(Browser::start(cfg)?);
    let mut all = SHARED.lock_ok();
    if let Some(first) = all.get(&key).and_then(std::sync::Weak::upgrade) {
        return Ok(first);
    }
    all.retain(|_, w| w.strong_count() > 0);
    all.insert(key, Arc::downgrade(&b));
    Ok(b)
}

/// How long an mDNS source may go unseen before it is considered gone.
const EXPIRY: Duration = Duration::from_secs(20);

/// How often at most the list is made anew from what mDNS says.
const PUBLISH_EVERY: Duration = Duration::from_millis(100);
/// How often it is said that records were passed over for a limit.
const SAY_LIMITED_EVERY: Duration = Duration::from_secs(60);

/// When the list is made anew: only for a change, the first at once, those after it
/// together.
#[derive(Default)]
struct Publishing {
    changed: bool,
    last: Option<Instant>,
}

impl Publishing {
    /// Whether it is made anew at `now`; `changed`: something changed since last asked.
    fn due(&mut self, changed: bool, now: Instant) -> bool {
        self.changed |= changed;
        let waits = |t| now.saturating_duration_since(t) < PUBLISH_EVERY;
        if !self.changed || self.last.is_some_and(waits) {
            return false;
        }
        *self = Publishing {
            changed: false,
            last: Some(now),
        };
        true
    }
}

/// What the application sees, as the browser's thread keeps it.
#[derive(Default)]
struct Shown {
    list: Arc<Mutex<BTreeMap<String, Source>>>,
    events: Arc<(
        Mutex<std::collections::VecDeque<SourceEvent>>,
        std::sync::Condvar,
    )>,
    /// The sources found the way they are looked for now.
    found: BTreeMap<String, Source>,
    /// Those from before the last change of that way, not found the new way yet: still
    /// shown, until `until` once the new way has answered. (The other programs of the site
    /// sign up at a new Discovery Server at their own pace.)
    held: BTreeMap<String, Source>,
    until: Option<Instant>,
}

impl Shown {
    /// The sources are looked for another way from now on.
    fn switch(&mut self) {
        self.held = self.list.lock_ok().clone();
        self.found.clear();
        self.until = None;
    }

    /// The way they are looked for now has answered: what it doesn't find goes [`EXPIRY`]
    /// after the first time this is said.
    fn answered(&mut self) {
        self.until.get_or_insert_with(|| Instant::now() + EXPIRY);
    }

    /// Lets go of what was held long enough. Called at every turn.
    fn turn(&mut self) {
        if !self.held.is_empty() && self.until.is_some_and(|t| Instant::now() >= t) {
            self.held.clear();
            self.show();
        }
    }

    /// These are the sources found now.
    fn publish(&mut self, now: impl Iterator<Item = Source>) {
        self.found = now.map(|s| (s.name.to_lowercase(), s)).collect();
        // (Found: gone once it is no longer.)
        self.held.retain(|k, _| !self.found.contains_key(k));
        self.answered();
        self.show();
    }

    /// Makes the application's list the sources found and held, with an event for each
    /// difference.
    fn show(&self) {
        let mut new = self.held.clone();
        new.extend(self.found.iter().map(|(k, s)| (k.clone(), s.clone())));
        let mut l = self.list.lock_ok();
        let mut ev = Vec::new();
        for (k, s) in &new {
            match l.get(k) {
                None => ev.push(SourceEvent::Added(s.clone())),
                Some(old) if old != s => ev.push(SourceEvent::Changed(s.clone())),
                _ => {}
            }
        }
        for (k, s) in l.iter() {
            if !new.contains_key(k) {
                ev.push(SourceEvent::Removed(s.clone()));
            }
        }
        *l = new;
        if !ev.is_empty() {
            let mut q = self.events.0.lock_ok();
            for e in ev {
                queue_change(&mut q, e);
            }
            self.events.1.notify_all();
        }
    }
}

impl Browser {
    /// Starts searching. Fails if no mDNS socket can be opened, or the Discovery Server
    /// address in `cfg` doesn't resolve. (An unreachable server is retried in the
    /// background, and the IDN Node's looked up again.)
    pub fn start(cfg: BrowserConfig) -> io::Result<Self> {
        let list = ListServer::of(cfg.discovery_server.as_deref(), cfg.secure.as_ref())?;
        Self::on(cfg.interface, list)
    }

    /// [`Browser::start`] with the list it is to use.
    pub(super) fn on(interface: Option<Ipv4Addr>, list: ListServer) -> io::Result<Self> {
        let mut follow = Follow::new(list);
        let mut there = follow.there();
        let mut querier = (!there)
            .then(|| MdnsQuerier::open(&BrowseOptions { interface }))
            .transpose()?;
        let mut shown = Shown::default();
        let (list, events) = (shown.list.clone(), shown.events.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if there {
                        look_in_list(&stop, &mut follow, &mut shown);
                    } else {
                        look_with_mdns(&stop, &mut follow, &mut shown, interface, querier.take());
                    }
                    there = follow.there();
                    shown.switch();
                }
            })
        };
        Ok(Browser {
            list,
            events,
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
        })
    }

    /// The sources currently visible, in no particular order.
    pub fn sources(&self) -> Vec<Source> {
        self.list.lock_ok().values().cloned().collect()
    }

    /// The source of that full name (in any case), if it is visible.
    pub(crate) fn named(&self, full_name: &str) -> Option<Source> {
        self.list.lock_ok().get(&full_name.to_lowercase()).cloned()
    }

    /// The next change, waiting up to `timeout`; `None` if nothing changed meanwhile.
    /// Changes queue up until read, so a UI can poll this from its own loop; unread
    /// changes to the same source are merged into one.
    pub fn recv(&self, timeout: Duration) -> Option<SourceEvent> {
        let (q, cv) = &*self.events;
        let mut q = q.lock_ok();
        if q.is_empty() {
            q = cv
                .wait_timeout(q, timeout)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        q.pop_front()
    }
}

/// Keeps `shown` as the Discovery Server has it, until `stop` or it is elsewhere.
fn look_in_list(stop: &AtomicBool, follow: &mut Follow, shown: &mut Shown) {
    let mut current: BTreeMap<String, Source> = BTreeMap::new();
    while !stop.load(Ordering::Relaxed) && !follow.moved() {
        shown.turn();
        // Short waits that notice `stop`: dropping the browser doesn't hang while the server
        // is unreachable.
        let watcher = follow
            .server()
            .and_then(|a| ds::SourceWatcher::connect_within(a, Duration::from_secs(1)).ok());
        let Some(mut w) = watcher else {
            follow.wait(stop, Duration::from_secs(2));
            continue;
        };
        let _ = w.set_timeout(Some(Duration::from_millis(300)));
        loop {
            if stop.load(Ordering::Relaxed) || follow.moved() {
                return;
            }
            shown.turn();
            match w.next_change() {
                Ok(Some(ds::SourceChange::All(v))) => {
                    current = v.into_iter().map(|s| (s.name.to_lowercase(), s)).collect()
                }
                Ok(Some(ds::SourceChange::Added(s))) => {
                    current.insert(s.name.to_lowercase(), s);
                }
                Ok(Some(ds::SourceChange::Removed(s))) => {
                    // Only that registration: a replacement under the same name, registered
                    // first, stays.
                    let k = s.name.to_lowercase();
                    if current
                        .get(&k)
                        .is_some_and(|c| s.addr.is_none() || (c.addr, c.port) == (s.addr, s.port))
                    {
                        current.remove(&k);
                    }
                }
                Ok(None) => break, // server closed: reconnect
                Err(e) if crate::transport::is_poll_timeout(&e) => continue,
                Err(_) => break,
            }
            shown.publish(current.values().cloned());
        }
        follow.wait(stop, Duration::from_secs(1));
    }
}

/// Keeps `shown` as mDNS on `interface` has it, until `stop` or there is a Discovery Server;
/// with `querier`, or one opened here.
fn look_with_mdns(
    stop: &AtomicBool,
    follow: &mut Follow,
    shown: &mut Shown,
    interface: Option<Ipv4Addr>,
    mut querier: Option<MdnsQuerier>,
) {
    let mut said = false;
    let mut q = loop {
        if let Some(q) = querier.take() {
            break q;
        }
        if stop.load(Ordering::Relaxed) || follow.moved() {
            return;
        }
        match MdnsQuerier::open(&BrowseOptions { interface }) {
            Ok(q) => break q,
            Err(e) => {
                if !said {
                    said = true;
                    crate::log::log(&format!(
                        "sources can't be looked for with mDNS: {e}; tried again"
                    ));
                }
                follow.wait(stop, Duration::from_secs(2));
            }
        }
    };
    let mut watch = interface.is_none().then(ifaces::Watch::start);
    let mut cache = Cache::preferring(interface);
    let mut next_query = Instant::now();
    // At start 1 s apart, doubling (RFC 6762 §5.2), then every 5 s: a deliberate exception to
    // the doubling, which is how a source that lost power (no goodbye) leaves the list within
    // EXPIRY.
    let mut pace = Backoff::new(Duration::from_secs(1), Duration::from_secs(5));
    // Looks at the interfaces that still choose the preferred one again.
    let mut choose = 0;
    let mut publishing = Publishing::default();
    // Records passed over, as last said, and when.
    let mut limited: (u64, Option<Instant>) = (0, None);
    // (Nobody says "nothing here" with mDNS: it has answered as it starts.)
    shown.answered();
    while !stop.load(Ordering::Relaxed) && !follow.moved() {
        let now = Instant::now();
        let mut moved = false;
        shown.turn();
        if watch.as_mut().is_some_and(ifaces::Watch::due) {
            let had = q.ifaces.clone();
            if q.refresh() {
                // A new network: query it at the start-up pace.
                next_query = now;
                pace.reset();
            }
            // The main interface may be another one now: at this look and the next (the
            // route may come after the address).
            if q.ifaces != had {
                choose = 2;
            }
            if choose > 0 {
                choose -= 1;
                moved = cache.prefer_again(interface);
            }
        }
        if now >= next_query {
            let _ = q.query(&cache);
            next_query = now + pace.next();
        }
        let got = q.drain(&mut cache);
        // The list is rebuilt only when something in it changed, not for every packet: most
        // say again what is known, and anyone can send them.
        let changed = cache.expire(EXPIRY) | cache.take_changed() | moved;
        if publishing.due(changed, now) {
            shown.publish(cache.sources().into_iter().filter(|s| s.addr.is_some()));
        }
        if cache.limited() > limited.0
            && limited
                .1
                .is_none_or(|t| now.duration_since(t) >= SAY_LIMITED_EVERY)
        {
            crate::log::log(&format!(
                "sources looked for with mDNS: {} records passed over or cut: more than is kept of one sender, or of all",
                cache.limited() - limited.0
            ));
            limited = (cache.limited(), Some(now));
        }
        if !got {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Searches the local network (mDNS) for `timeout` and returns every source found.
/// For a UI, prefer [`Browser`], which keeps the list current.
pub fn browse(timeout: Duration, opts: &BrowseOptions) -> io::Result<Vec<Source>> {
    browse_until(timeout, opts, |_| false)
}

/// Searches for one source by full name (case-insensitive) until its address is known
/// or `timeout` passes. `Ok(None)`: not found in time.
pub fn find(
    full_name: &str,
    timeout: Duration,
    opts: &BrowseOptions,
) -> io::Result<Option<Source>> {
    let pick = |v: &[Source]| {
        v.iter()
            .find(|s| s.name.eq_ignore_ascii_case(full_name) && s.addr.is_some())
            .cloned()
    };
    // A host on several networks has an address on each: wait a moment for the one on
    // the network searched (the answer to our own query), else take what is known.
    let prefer = preferred_interface(opts.interface);
    let mut found_at: Option<Instant> = None;
    let all = browse_until(timeout, opts, |v| {
        let Some(s) = pick(v) else { return false };
        let on_ours = matches!((s.addr, &prefer), (Some(IpAddr::V4(a)), Some(p)) if p.contains(a));
        on_ours
            || prefer.is_none()
            || found_at.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(500)
    })?;
    Ok(pick(&all))
}

/// DNS-SD service-type enumeration (RFC 6763 §9): the service types advertised on the
/// local link, e.g. `_airplay._tcp.local`. Used by the setup checker to spot networks
/// shared with phones and consumer devices. Fails, as [`browse`] does, when the first query
/// can't be sent on any interface.
#[doc(hidden)]
pub fn service_types(timeout: Duration, opts: &BrowseOptions) -> io::Result<Vec<String>> {
    let q = MdnsQuerier::open(opts)?;
    let enum_name = name("_services._dns-sd._udp.local");
    let pkts = [super::engine::query_datagram(
        &[(enum_name.clone(), TYPE_PTR)],
        &[],
        super::engine::Ask::SOURCES.unicast,
    )];
    let mut types = std::collections::BTreeSet::new();
    let start = Instant::now();
    let mut next = start;
    let mut first = true;
    while start.elapsed() < timeout {
        if Instant::now() >= next {
            // From the ephemeral sockets (unicast replies) AND from port 5353 on every
            // interface (multicast replies): a firewall that only admits UDP 5353 would
            // otherwise drop every answer.
            // (A first one that went out nowhere is said: it passed for "nothing answers".)
            let r = q.send_all(&pkts);
            if first {
                r?;
                first = false;
            }
            next = Instant::now() + Duration::from_millis(700);
        }
        let got = q.each_response(|m, _| {
            for r in &m.records {
                if let RData::Ptr(t) = &r.data
                    && name_eq(&r.name, &enum_name)
                {
                    types.insert(t.join(".").to_lowercase());
                }
            }
        });
        if !got {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(types.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str) -> Source {
        Source {
            name: name.into(),
            addr: Some(IpAddr::from([127, 0, 0, 1])),
            port: 5961,
            host: String::new(),
            groups: vec!["public".into()],
            routing: false,
            listing_port: None,
            idn_ext: Vec::new(),
        }
    }

    /// The list is made anew for a change only, and changes in quick succession together.
    #[test]
    fn the_list_is_made_anew_for_changes_only() {
        let t = Instant::now();
        let mut p = Publishing::default();
        assert!(!p.due(false, t));
        assert!(p.due(true, t));
        assert!(!p.due(true, t + PUBLISH_EVERY / 2));
        assert!(p.due(false, t + PUBLISH_EVERY), "what waited");
        assert!(!p.due(false, t + PUBLISH_EVERY * 5));
        // A change with every turn of the loop, for a second.
        let turns = (0..1000).map(|n| t + PUBLISH_EVERY * 10 + Duration::from_millis(n));
        assert_eq!(turns.filter(|now| p.due(true, *now)).count(), 10);
    }

    /// Over a change of the way sources are looked for, those shown stay: until the new way
    /// has answered, then for a time, and one it found goes once it finds it no longer.
    #[test]
    fn what_was_shown_is_held_over_a_change() {
        let names = |s: &Shown| s.list.lock_ok().keys().cloned().collect::<Vec<_>>();
        let mut s = Shown::default();
        s.publish([source("A (x)"), source("B (x)")].into_iter());
        s.events.0.lock_ok().clear();
        s.switch();
        s.turn();
        assert_eq!(names(&s), ["a (x)", "b (x)"], "no answer yet");
        s.publish([].into_iter());
        assert_eq!(names(&s), ["a (x)", "b (x)"], "an empty answer");
        s.publish([source("B (x)"), source("C (x)")].into_iter());
        assert_eq!(names(&s), ["a (x)", "b (x)", "c (x)"]);
        s.publish([source("C (x)")].into_iter());
        assert_eq!(names(&s), ["a (x)", "c (x)"], "found, then gone");
        s.until = Some(Instant::now());
        s.turn();
        assert_eq!(names(&s), ["c (x)"], "held long enough");
        let told: Vec<SourceEvent> = s.events.0.lock_ok().drain(..).collect();
        assert_eq!(
            told,
            [
                SourceEvent::Added(source("C (x)")),
                SourceEvent::Removed(source("B (x)")),
                SourceEvent::Removed(source("A (x)")),
            ]
        );
    }
}
