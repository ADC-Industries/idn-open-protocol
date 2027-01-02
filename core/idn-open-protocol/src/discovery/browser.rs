//! The live source list ([`Browser`]), its change events, and one-off searches.

use super::dns::{RData, TYPE_PTR, name, name_eq};
use super::mdns::{MdnsQuerier, preferred_interface};
use super::*;
use crate::input::{FoundBy, MdnsFallback};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, BTreeSet};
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
    /// For a list someone picks a source from: while there is a Discovery Server and this is
    /// on, the sources that only announce themselves on the local network (mDNS) are looked
    /// for as well, and [`Browser::sources_found`] has them, marked as found there. Give it
    /// the one the inputs that will receive them have
    /// ([`InputConfig::mdns_fallback`](crate::input::InputConfig::mdns_fallback)): it can be
    /// turned off and on while the browser runs. `None` (the default): not looked for.
    pub mdns_fallback: Option<MdnsFallback>,
}

/// A live source list for applications. It keeps a current list ([`sources`]) and
/// reports changes ([`recv`]) from a background thread until dropped.
///
/// [`sources`]: Browser::sources
/// [`recv`]: Browser::recv
pub struct Browser {
    /// The local network beside the Discovery Server's list, where it is asked for.
    beside: Option<Arc<Beside>>,
    list: Arc<Mutex<BTreeMap<String, Seen>>>,
    events: Arc<(
        Mutex<std::collections::VecDeque<SourceEvent>>,
        std::sync::Condvar,
    )>,
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
}

/// The browser for `cfg` this process shares: one per interface, Discovery Server (the
/// program's own, or the one followed) and [`BrowserConfig::mdns_fallback`], started by the first that asks and ended with the last that holds it. The switcher, the
/// mixer, the routers, the listening page and the site link each started their own,
/// browsing the same network several times over.
pub fn shared(cfg: BrowserConfig) -> io::Result<Arc<Browser>> {
    // (The address followed by where it is kept: its browser holds it, so no other takes its
    // place while that one lives. The fallback's switch likewise.)
    type Key = (
        Option<Ipv4Addr>,
        Option<String>,
        Option<usize>,
        Option<usize>,
    );
    static SHARED: Mutex<BTreeMap<Key, std::sync::Weak<Browser>>> = Mutex::new(BTreeMap::new());
    let own = cfg.discovery_server.clone();
    let followed = match own {
        Some(_) => None,
        None => node_address(cfg.secure.as_ref()).map(|a| Arc::as_ptr(&a) as usize),
    };
    let fallback = cfg.mdns_fallback.as_ref().map(MdnsFallback::id);
    let key = (cfg.interface, own, followed, fallback);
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

/// A source that is shown.
#[derive(Clone)]
struct Seen {
    source: Source,
    /// The Discovery Server had it as it was last found; else it announced itself by mDNS.
    listed: bool,
}

/// The names of the site's kept at most ([`BesideState::sites`]).
const MAX_SITE_NAMES: usize = 16_384;

/// How long after the local network couldn't be listened to beside the list it is tried again.
const BESIDE_RETRY: Duration = Duration::from_secs(5);

/// What only the local network has, beside the site's list ([`BrowserConfig::mdns_fallback`]).
/// Kept apart from the list: nothing found here is ever in it.
struct Beside {
    fallback: MdnsFallback,
    interface: Option<Ipv4Addr>,
    state: Mutex<BesideState>,
}

#[derive(Default)]
struct BesideState {
    /// Listens by mDNS, while there is a list and the fallback is on.
    network: Option<Arc<Browser>>,
    /// When that was last tried, and whether it was said that it failed.
    tried: Option<Instant>,
    said: bool,
    /// The list has answered: before that, nobody knows which names are the site's.
    answered: bool,
    /// The names the list has had, in lower case: one of them stays the site's, whoever else
    /// announces it while its own source is off.
    sites: BTreeSet<String>,
}

impl Beside {
    fn new(fallback: MdnsFallback, interface: Option<Ipv4Addr>) -> Beside {
        Beside {
            fallback,
            interface,
            state: Mutex::default(),
        }
    }

    /// Starts or ends listening on the network, as it is wanted now; `list`: there is a
    /// Discovery Server (without one the browser itself listens there). Called by the
    /// browser's thread alone, at every turn.
    fn look(&self, list: bool) {
        let mut s = self.state.lock_ok();
        if !list || !self.fallback.is_on() {
            let ended = s.network.take();
            s.tried = None;
            // (Waited for with the lock let go.)
            drop(s);
            drop(ended);
            return;
        }
        if s.network.is_some() || s.tried.is_some_and(|t| t.elapsed() < BESIDE_RETRY) {
            return;
        }
        s.tried = Some(Instant::now());
        drop(s);
        let opened = shared(BrowserConfig {
            interface: self.interface,
            ..Default::default()
        });
        let mut s = self.state.lock_ok();
        match opened {
            Ok(b) => (s.network, s.said) = (Some(b), false),
            Err(e) => {
                if !std::mem::replace(&mut s.said, true) {
                    crate::log::log(&format!(
                        "sources on the local network can't be looked for beside the site's: {e}; tried again"
                    ));
                }
            }
        }
    }

    /// The list answered, with the sources of these names (in lower case).
    fn listed<'a>(&self, names: impl Iterator<Item = &'a String>) {
        let mut s = self.state.lock_ok();
        s.answered = true;
        for n in names {
            if s.sites.len() < MAX_SITE_NAMES && !s.sites.contains(n) {
                s.sites.insert(n.clone());
            }
        }
    }

    /// Puts what only the local network has behind `all`.
    fn add(&self, all: &mut Vec<(Source, FoundBy)>) {
        let network = self.state.lock_ok().network.clone();
        if let Some(b) = network {
            self.add_of(all, b.sources());
        }
    }

    /// [`add`](Self::add), of the sources `network` heard there.
    fn add_of(&self, all: &mut Vec<(Source, FoundBy)>, network: Vec<Source>) {
        let s = self.state.lock_ok();
        if !s.answered || !self.fallback.is_on() {
            return;
        }
        let have: BTreeSet<String> = all.iter().map(|(x, _)| x.name.to_lowercase()).collect();
        let strangers = network.into_iter().filter(|x| {
            let name = x.name.to_lowercase();
            !have.contains(&name) && !s.sites.contains(&name)
        });
        all.extend(strangers.map(|x| (x, FoundBy::LocalNetwork)));
    }
}

/// What the application sees, as the browser's thread keeps it.
#[derive(Default)]
struct Shown {
    list: Arc<Mutex<BTreeMap<String, Seen>>>,
    events: Arc<(
        Mutex<std::collections::VecDeque<SourceEvent>>,
        std::sync::Condvar,
    )>,
    /// The sources found the way they are looked for now.
    found: BTreeMap<String, Seen>,
    /// Those from before the last change of that way, not found the new way yet: still
    /// shown, until `until` once the new way has answered. (The other programs of the site
    /// sign up at a new Discovery Server at their own pace.)
    held: BTreeMap<String, Seen>,
    until: Option<Instant>,
    /// What is told which names the list has.
    beside: Option<Arc<Beside>>,
}

impl Shown {
    /// The sources are looked for another way from now on, or the same way anew.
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

    /// The local network looked at beside the Discovery Server's list, where that is asked
    /// for; `list`: there is one. Called at every turn.
    fn look_beside(&self, list: bool) {
        if let Some(b) = &self.beside {
            b.look(list);
        }
    }

    /// These are the sources found now, in the Discovery Server's list (`listed`) or by mDNS.
    fn publish(&mut self, now: impl Iterator<Item = Source>, listed: bool) {
        let seen = |source: Source| (source.name.to_lowercase(), Seen { source, listed });
        self.found = now.map(seen).collect();
        if listed && let Some(b) = &self.beside {
            b.listed(self.found.keys());
        }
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
                None => ev.push(SourceEvent::Added(s.source.clone())),
                Some(old) if old.source != s.source => {
                    ev.push(SourceEvent::Changed(s.source.clone()))
                }
                _ => {}
            }
        }
        for (k, s) in l.iter() {
            if !new.contains_key(k) {
                ev.push(SourceEvent::Removed(s.source.clone()));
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
        Self::on(cfg.interface, list, cfg.mdns_fallback)
    }

    /// [`Browser::start`] with the list it is to use, and [`BrowserConfig::mdns_fallback`].
    pub(super) fn on(
        interface: Option<Ipv4Addr>,
        list: ListServer,
        fallback: Option<MdnsFallback>,
    ) -> io::Result<Self> {
        let mut follow = Follow::new(list);
        let mut there = follow.there();
        let mut querier = (!there)
            .then(|| MdnsQuerier::open(&BrowseOptions { interface }))
            .transpose()?;
        let beside = fallback.map(|f| Arc::new(Beside::new(f, interface)));
        let mut shown = Shown {
            beside: beside.clone(),
            ..Shown::default()
        };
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
            beside,
            list,
            events,
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
        })
    }

    /// The sources currently visible, in no particular order. With a Discovery Server these
    /// are the site's alone ([`sources_found`](Self::sources_found) has the others too).
    pub fn sources(&self) -> Vec<Source> {
        let list = self.list.lock_ok();
        list.values().map(|s| s.source.clone()).collect()
    }

    /// The sources to pick from, each with where it was found: those of
    /// [`sources`](Self::sources), then, with [`BrowserConfig::mdns_fallback`] on, those the
    /// site's list doesn't have and that only announce themselves on the local network
    /// ([`FoundBy::LocalNetwork`]). A name the list has, or has had since the browser was
    /// started, is the site's: whoever else announces it isn't here. Show where each was
    /// found: one from the local network is not known to the site, and is received without
    /// its encryption. ([`recv`](Self::recv) tells of changes in [`sources`](Self::sources)
    /// only.)
    pub fn sources_found(&self) -> Vec<(Source, FoundBy)> {
        let by = |s: &Seen| match s.listed {
            true => FoundBy::Site,
            false => FoundBy::LocalNetwork,
        };
        let mut all: Vec<(Source, FoundBy)> = {
            let list = self.list.lock_ok();
            list.values().map(|s| (s.source.clone(), by(s))).collect()
        };
        if let Some(b) = &self.beside {
            b.add(&mut all);
        }
        all
    }

    /// Whether the Discovery Server's list has answered since the browser was started: what
    /// [`sources`](Self::sources) lacks then, the site doesn't have. Known only with
    /// [`BrowserConfig::mdns_fallback`] given, on or off.
    pub fn list_answered(&self) -> bool {
        let beside = self.beside.as_ref();
        beside.is_some_and(|b| b.state.lock_ok().answered)
    }

    /// The source of that full name (in any case), if it is visible, and whether the Discovery
    /// Server's list had it as it was last found (else mDNS: one found so stays visible for a
    /// while after a Discovery Server is there).
    pub(crate) fn named(&self, full_name: &str) -> Option<(Source, bool)> {
        let list = self.list.lock_ok();
        let seen = list.get(&full_name.to_lowercase())?;
        Some((seen.source.clone(), seen.listed))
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
        shown.look_beside(true);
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
            shown.look_beside(true);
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
            shown.publish(current.values().cloned(), true);
        }
        // The connection is lost, as when the server starts again at the same address: it has
        // an empty list then, until the programs of the site have signed up again, each at its
        // own pace. What was shown is held meanwhile, as over a move to another server.
        shown.switch();
        current.clear();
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
    let mut watch = ifaces::Watch::start();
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
        shown.look_beside(false);
        if watch.due() {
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
            let found = cache.sources().into_iter();
            shown.publish(found.filter(|s| s.addr.is_some()), false);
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
        s.publish([source("A (x)"), source("B (x)")].into_iter(), false);
        s.events.0.lock_ok().clear();
        s.switch();
        s.turn();
        assert_eq!(names(&s), ["a (x)", "b (x)"], "no answer yet");
        s.publish([].into_iter(), true);
        assert_eq!(names(&s), ["a (x)", "b (x)"], "an empty answer");
        s.publish([source("B (x)"), source("C (x)")].into_iter(), true);
        assert_eq!(names(&s), ["a (x)", "b (x)", "c (x)"]);
        s.publish([source("C (x)")].into_iter(), true);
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

    /// Beside the list's sources, those only on the local network are there to pick from, each
    /// marked so: not before the list has answered, not with the fallback off, and never one
    /// whose name the list has or has had.
    #[test]
    fn the_local_networks_sources_are_beside_the_sites() {
        let fallback = MdnsFallback::new(true);
        let beside = Arc::new(Beside::new(fallback.clone(), None));
        let mut s = Shown {
            beside: Some(beside.clone()),
            ..Shown::default()
        };
        let network = || {
            vec![
                source("cam (1)"),
                source("CAM (Old)"),
                source("STRANGER (x)"),
            ]
        };
        let found = || {
            let mut all = vec![(source("CAM (1)"), FoundBy::Site)];
            beside.add_of(&mut all, network());
            let named = |(s, by): (Source, FoundBy)| format!("{} {}", s.name, by.name());
            all.into_iter().map(named).collect::<Vec<_>>()
        };
        assert_eq!(found(), ["CAM (1) site"], "the list hasn't answered");
        s.publish([source("CAM (1)"), source("CAM (Old)")].into_iter(), true);
        // (The site's source is off.)
        s.publish([source("CAM (1)")].into_iter(), true);
        let both = ["CAM (1) site", "STRANGER (x) local_network"];
        assert_eq!(found(), both);
        // The list away for a moment.
        s.switch();
        assert_eq!(found(), both);
        // The site's own list has none of it.
        assert!(!s.list.lock_ok().contains_key("stranger (x)"));
        fallback.set(false);
        assert_eq!(found(), ["CAM (1) site"]);
    }

    /// A source found by mDNS and held once there is a Discovery Server isn't the list's, until
    /// the list has it; the list's own stays the list's while it is held. That alone is no change
    /// of the source.
    #[test]
    fn what_is_held_says_where_it_was_found() {
        let listed = |s: &Shown| -> Vec<bool> {
            let list = s.list.lock_ok();
            list.values().map(|seen| seen.listed).collect()
        };
        let mut s = Shown::default();
        s.publish([source("A (x)"), source("B (x)")].into_iter(), false);
        s.switch();
        assert_eq!(listed(&s), [false, false]);
        s.publish([].into_iter(), true);
        assert_eq!(listed(&s), [false, false], "held");
        s.events.0.lock_ok().clear();
        s.publish([source("B (x)")].into_iter(), true);
        assert_eq!(listed(&s), [false, true]);
        assert!(s.events.0.lock_ok().is_empty());
        s.switch();
        s.publish([source("A (x)")].into_iter(), false);
        assert_eq!(listed(&s), [false, true], "held, of the list");
        s.publish([source("B (x)")].into_iter(), false);
        assert_eq!(listed(&s), [false], "the network's now");
    }
}
