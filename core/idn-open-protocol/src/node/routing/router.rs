//! Receiving what is routed: the [`Router`], one input per transmitter.

use super::*;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------------------------------
// Receiving what is routed.

/// What a [`Router`] hands on. More kinds may come: match with a `_` arm.
#[non_exhaustive]
pub enum RouterEvent<'a> {
    /// A block of sound from a transmitter.
    Block(RoutedBlock<'a>),
    /// A transmitter was connected to, for the first time or again: its blocks from here on
    /// may be those of another program under the same name. Whoever counts the samples of a
    /// transmitter that numbers none has to know (`idn_sound::counted`). Called on the
    /// transmitter's own thread, before the first block that comes over the connection.
    Connected(&'a str),
    /// A transmitter is no longer in any route: forget what was kept for it.
    Gone(&'a str),
    /// A transmitter asks this receiver to identify itself (`identify/1`, §E.29): show
    /// where it is, and beep on its outputs only if `identify.tone` asks. Called on the
    /// transmitter's own thread, which is real-time where that is allowed: the handler
    /// must not block (that transmitter's sound waits on it); hand the work (the screens,
    /// the beeps) to another thread. At most one a second per transmitter (more are
    /// dropped); only with [`RouterConfig::identify`] on.
    Identify {
        /// The transmitter (`HOST (name)`).
        tx: &'a str,
        /// How long, and whether to beep.
        identify: crate::ext::Identify,
    },
    /// A metadata message from a routed transmitter (an XML element: IDN Voice's
    /// `<idn_talkers>`, idn-extensions.md §E.30, or any other the transmitter sends).
    /// Called on the transmitter's own thread: the handler must not block (that
    /// transmitter's sound waits on it). At most [`METADATA_PER_SECOND`] a second per
    /// transmitter, and none longer than [`METADATA_MOST`] bytes (longer ones dropped).
    /// One over the rate isn't lost for good: the latest of each element name held back
    /// is passed on as soon as the second has room (an older one of that name superseded),
    /// so the last word on each (who talks now) always arrives.
    Metadata {
        /// The transmitter (`HOST (name)`).
        tx: &'a str,
        /// The message as sent.
        xml: &'a str,
    },
}

/// The most metadata messages a [`Router`] passes on from one transmitter in a second.
pub const METADATA_PER_SECOND: usize = 4;

/// The longest metadata message a [`Router`] passes on, in bytes.
pub const METADATA_MOST: usize = 4096;

/// Element names whose latest message a [`MetadataLimit`] holds back at most; past it
/// the oldest held goes.
const METADATA_HELD: usize = 8;

/// What a transmitter's metadata may still pass: [`METADATA_PER_SECOND`] in any second,
/// none longer than [`METADATA_MOST`]; one over the rate held back (the latest of its
/// element name) and passed on once there is room ([`MetadataLimit::due`]).
#[derive(Default)]
pub(super) struct MetadataLimit {
    /// When the ones passed in the last second were.
    passed: std::collections::VecDeque<std::time::Instant>,
    /// Held back over the rate, oldest first: (element name, message).
    held: Vec<(String, String)>,
}

/// A message's element name (`<idn_talkers …>` → `idn_talkers`).
fn element_name(xml: &str) -> &str {
    let s = xml.trim_start().strip_prefix('<').unwrap_or("");
    let end = s
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .unwrap_or(s.len());
    &s[..end]
}

impl MetadataLimit {
    /// Room in the second up to `now`.
    fn room(&mut self, now: std::time::Instant) -> bool {
        while self
            .passed
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.passed.pop_front();
        }
        self.passed.len() < METADATA_PER_SECOND
    }

    /// Whether `xml`, arriving at `now`, is passed on now (counted if so). Over the rate
    /// it is held back instead, in place of an older one of its element name.
    pub(super) fn pass(&mut self, now: std::time::Instant, xml: &str) -> bool {
        if xml.len() > METADATA_MOST {
            return false;
        }
        let name = element_name(xml);
        // (One held of an element name this one supersedes, passed now or held.)
        self.held.retain(|(n, _)| n != name);
        if !self.room(now) {
            if self.held.len() >= METADATA_HELD {
                self.held.remove(0);
            }
            self.held.push((name.to_owned(), xml.to_owned()));
            return false;
        }
        self.passed.push_back(now);
        true
    }

    /// A message held back that may pass at `now` (counted), oldest first; ask again until
    /// `None`.
    pub(super) fn due(&mut self, now: std::time::Instant) -> Option<String> {
        if self.held.is_empty() || !self.room(now) {
            return None;
        }
        self.passed.push_back(now);
        Some(self.held.remove(0).1)
    }
}

/// A block of sound from one transmitter, with where its channels go.
pub struct RoutedBlock<'a> {
    /// The transmitter (`HOST (name)`).
    pub tx: &'a str,
    /// The block as received (it may hold only some of the transmitter's channels).
    pub audio: &'a crate::input::AudioIn,
    /// (index into `audio.channels`, receiver channel) for every route the block
    /// serves; a block channel may feed several receiver channels.
    pub map: &'a [(usize, u16)],
    /// Which of the transmitter's channels (from 0) each of the block's is; `None`: the
    /// block says nothing, and holds all of them in order. Another set comes with the block
    /// from which on the transmitter follows a route that was added or removed: a channel
    /// is known by this number, not by its place in the block.
    pub numbers: Option<&'a [u16]>,
    /// The receiver's latency the site set (§A.12), in ms: the delay this transmitter's sound
    /// should be played at; `None`: the program's own.
    pub latency_ms: Option<u32>,
}

/// How a [`Router`] receives.
#[derive(Clone)]
pub struct RouterConfig {
    /// Lossless float sound from IDN transmitters (`audio-f32/1`, twice the bandwidth).
    /// On by default.
    pub lossless: bool,
    /// Take part in `identify/1` (§E.29) on every transmitter's input
    /// ([`InputConfig::identify`](crate::input::InputConfig::identify)): the program
    /// handles [`RouterEvent::Identify`], and may ask a transmitter
    /// ([`Router::identify`]). Off: not announced, no such events, and
    /// [`Router::identify`] fails as for a transmitter that doesn't take it. Off by
    /// default.
    pub identify: bool,
    /// Whether a transmitter the site's list doesn't have is looked for on the local network
    /// ([`InputConfig::mdns_fallback`](crate::input::InputConfig::mdns_fallback)); a clone
    /// kept changes it while the router runs. On by default.
    pub mdns_fallback: crate::input::MdnsFallback,
}

impl Default for RouterConfig {
    fn default() -> Self {
        RouterConfig {
            lossless: true,
            identify: false,
            mdns_fallback: Default::default(),
        }
    }
}

/// The program's handler, called by every transmitter's thread without a lock of the
/// router's around it.
type Callback = Arc<dyn Fn(RouterEvent) + Send + Sync>;

/// Each routed transmitter's input while it is open, by transmitter; `None` while it
/// won't open (tried again after a wait).
type Inputs = Arc<Mutex<BTreeMap<String, Option<Arc<crate::input::Input>>>>>;

/// What one transmitter's input has seen.
#[derive(Default)]
struct TxSeen {
    last_audio: Option<std::time::Instant>,
    /// Lost (unreachable, refused), until it connects again.
    lost: bool,
    /// The transmitter's channel count, from the latest block.
    channels: Option<usize>,
    since: Option<std::time::Instant>,
    /// When each receiver channel routed from it last had sound (above −60 dBFS): the
    /// matrix's "signal arriving" (§A.15).
    heard: BTreeMap<u16, std::time::Instant>,
    /// The transport the latest block came by ([`AudioIn::via`](crate::input::AudioIn::via)):
    /// `machine` on this machine's ring, else the network's (§A.16).
    via: &'static str,
}

/// Sound above this (−60 dBFS) counts as a signal arriving on a route (§A.15).
const SIGNAL: f32 = 0.001;

/// How often a route's thread looks whether its input dropped sound (logged when it did).
const DROPS_EVERY: Duration = Duration::from_secs(10);

/// One transmitter's input and its thread.
struct TxLane {
    input: Arc<crate::input::Input>,
    /// The transmitter channels asked for, ascending.
    wanted: Vec<u16>,
    /// (transmitter channel, receiver channel).
    map: Arc<Mutex<Vec<(u16, u16)>>>,
    seen: Arc<Mutex<TxSeen>>,
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
}

/// Receives what is routed to an [`AudioReceiver`] (idn-routing.md §A.7): one input per
/// transmitter in its routes, sound only, the needed channels only, encrypted with the
/// machine's site identity; each block goes to the callback with its channel map, and
/// each route's state goes to the Node. Stops when dropped.
pub struct Router {
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
    /// The transmitters' inputs, to ask one to identify itself.
    inputs: Inputs,
}

impl Router {
    /// Starts receiving for `rx`, through `node`'s identity, calling `on_event` from the
    /// router's threads.
    ///
    /// Each transmitter has a thread of its own, and its events come from that thread:
    /// one at a time and in their order. Events of different transmitters come at the
    /// same time, with no lock of the router's around the handler: what the handler
    /// shares between transmitters it guards itself, and holds for as short as it can (a
    /// map of sources for the lookup only, never while a block is taken in). A
    /// [`RouterEvent::Gone`] comes from the router's own thread once that transmitter's
    /// thread has ended: nothing of the transmitter comes after it, until it is routed
    /// again. (One lock around the handler served every transmitter: one thread put aside
    /// by the system while it held it kept every route's sound waiting.)
    pub fn start(
        node: Arc<super::super::Node>,
        rx: Arc<AudioReceiver>,
        cfg: RouterConfig,
        on_event: impl Fn(RouterEvent) + Send + Sync + 'static,
    ) -> io::Result<Router> {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cb: Callback = Arc::new(on_event);
        let inputs: Inputs = Arc::default();
        let thread = {
            let (stop, inputs) = (stop.clone(), inputs.clone());
            std::thread::Builder::new()
                .name("idn-router".into())
                .spawn(move || route_loop(node, rx, cfg, cb, inputs, stop))?
        };
        Ok(Router {
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
            inputs,
        })
    }

    /// Asks transmitter `tx` (`HOST (name)`, as the routes name it) to identify itself for
    /// `seconds` (1 to 60), with three short beeps if `tone` and it plays sound
    /// (`identify/1`, §E.29). Errors in words: no route from it, not connected to it (yet),
    /// or a transmitter that doesn't take it (always, with [`RouterConfig::identify`] off).
    pub fn identify(&self, tx: &str, seconds: u32, tone: bool) -> Result<(), String> {
        let input = match self.inputs.lock_ok().get(tx) {
            Some(Some(i)) => i.clone(),
            Some(None) => {
                return Err(format!(
                    "{tx}: {} (its route is being retried)",
                    crate::ext::IdentifyError::NotConnected
                ));
            }
            None => return Err(format!("{tx}: not received here (no route from it)")),
        };
        input
            .identify(seconds, tone)
            .map_err(|e| format!("{tx}: {e}"))
    }

    /// Where each transmitter received here was found
    /// ([`InputStats::found_by`](crate::input::InputStats::found_by)), by its name as the
    /// routes give it; one not found yet is left out.
    pub fn found_by(&self) -> BTreeMap<String, crate::input::FoundBy> {
        let inputs = self.inputs.lock_ok();
        let found = |(tx, i): (&String, &Option<Arc<crate::input::Input>>)| {
            Some((tx.clone(), i.as_ref()?.found_by()?))
        };
        inputs.iter().filter_map(found).collect()
    }
}

fn route_loop(
    node: Arc<super::super::Node>,
    rx: Arc<AudioReceiver>,
    cfg: RouterConfig,
    cb: Callback,
    inputs: Inputs,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let mut lanes: BTreeMap<String, TxLane> = BTreeMap::new();
    // Transmitters whose lane wouldn't open: tried again after a wait that doubles (to
    // 30 s), logged when it first fails (every 250 ms, and a line each).
    let mut failing: BTreeMap<String, (std::time::Instant, Backoff)> = BTreeMap::new();
    let mut routes = rx.routes();
    let mut last_report: Option<Vec<(u16, RouteState, bool, &'static str)>> = None;
    let mut last_need: Option<u32> = None;
    let mut reported_at = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Inputs to match the routes: opened, re-asked for channels, or closed.
        let mut want: BTreeMap<String, Vec<(u16, u16)>> = BTreeMap::new();
        for r in routes.iter().filter(|r| r.ch < rx.channels()) {
            want.entry(r.tx.clone()).or_default().push((r.tx_ch, r.ch));
        }
        let gone: Vec<String> = lanes
            .keys()
            .filter(|t| !want.contains_key(*t))
            .cloned()
            .collect();
        for t in gone {
            lanes.remove(&t);
            inputs.lock_ok().remove(&t);
            cb(RouterEvent::Gone(&t));
        }
        // (And transmitters whose lane never opened, and their waits.)
        inputs.lock_ok().retain(|t, _| want.contains_key(t));
        failing.retain(|t, _| want.contains_key(t));
        for (tx, map) in &want {
            let mut wanted: Vec<u16> = map.iter().map(|(t, _)| *t).collect();
            wanted.sort();
            wanted.dedup();
            match lanes.get_mut(tx) {
                Some(l) => {
                    let mut m = l.map.lock_ok();
                    if *m != *map {
                        *m = map.clone();
                    }
                    drop(m);
                    if l.wanted != wanted {
                        l.input.set_audio_channels(Some(wanted.clone()));
                        l.wanted = wanted;
                    }
                }
                None if failing
                    .get(tx)
                    .is_some_and(|(at, b)| b.current().is_some_and(|w| at.elapsed() < w)) => {}
                None => match open_lane(&node, &rx, tx, wanted, map.clone(), &cfg, cb.clone()) {
                    Ok(l) => {
                        failing.remove(tx);
                        inputs.lock_ok().insert(tx.clone(), Some(l.input.clone()));
                        lanes.insert(tx.clone(), l);
                    }
                    Err(e) => {
                        if !failing.contains_key(tx) {
                            crate::log::log(&format!("audio route from {tx}: {e}"));
                        }
                        inputs.lock_ok().entry(tx.clone()).or_insert(None);
                        let (at, b) = failing.entry(tx.clone()).or_insert_with(|| {
                            let b =
                                Backoff::new(Duration::from_millis(500), Duration::from_secs(30));
                            (std::time::Instant::now(), b)
                        });
                        b.next();
                        *at = std::time::Instant::now();
                    }
                },
            }
        }
        // Each routed channel's state, to the Node when it changes, and every 2 s (a Node
        // that restarted knows none until then).
        let now = Instant::now();
        // A signal: sound on the route in the last half second (§A.15; with the report
        // every 250 ms and the pages' refresh, a ring goes about 1–2 s after the sound).
        let states: Vec<(u16, RouteState, bool, &'static str)> = routes
            .iter()
            .map(|r| {
                let mut sig = false;
                let mut via = "";
                let st = if r.ch >= rx.channels() {
                    RouteState::NoChannel
                } else {
                    match lanes.get(&r.tx).map(|l| l.seen.lock_ok()) {
                        None => RouteState::NoSource,
                        Some(s) => {
                            via = s.via;
                            sig = s.heard.get(&r.ch).is_some_and(|t| {
                                now.duration_since(*t) < Duration::from_millis(500)
                            });
                            let fresh = s
                                .last_audio
                                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(2));
                            let waited = s
                                .since
                                .is_some_and(|t| now.duration_since(t) > Duration::from_secs(5));
                            if s.channels.is_some_and(|n| r.tx_ch as usize >= n) {
                                RouteState::NoChannel
                            } else if fresh {
                                RouteState::Ok
                            } else if s.lost || waited {
                                RouteState::NoSource
                            } else {
                                RouteState::Connecting
                            }
                        }
                    }
                };
                let via = if st == RouteState::Ok { via } else { "" };
                (r.ch, st, sig && st == RouteState::Ok, via)
            })
            .collect();
        // What the receiver needs, the site's floor told to it: told with the states (when it
        // changed by 2 ms or more, and every 2 s).
        let need = rx.sync_need();
        let need_moved = match (need, last_need) {
            (Some(a), Some(b)) => a.abs_diff(b) >= 2,
            (a, b) => a.is_some() != b.is_some(),
        };
        if last_report.as_ref() != Some(&states)
            || need_moved
            || reported_at.elapsed() >= Duration::from_secs(2)
        {
            // How each playing route is played, as the program says (with the states, never a
            // report of their own: they move all the time).
            let mut playouts = BTreeMap::new();
            let mut playout_of: BTreeMap<&str, Option<RoutePlayout>> = BTreeMap::new();
            for (r, s) in routes.iter().zip(&states) {
                if s.1 == RouteState::Ok
                    && let Some(p) = *playout_of
                        .entry(r.tx.as_str())
                        .or_insert_with(|| rx.playout_of(&r.tx))
                {
                    playouts.insert(r.ch, p);
                }
            }
            rx.report_need(&states, need, &playouts);
            last_report = Some(states);
            last_need = need;
            reported_at = now;
        }
        if let Some(r) = rx.wait_change(Duration::from_millis(250)) {
            routes = r;
        }
    }
}

fn open_lane(
    node: &Arc<super::super::Node>,
    rx: &Arc<AudioReceiver>,
    tx: &str,
    wanted: Vec<u16>,
    map: Vec<(u16, u16)>,
    cfg: &RouterConfig,
    cb: Callback,
) -> io::Result<TxLane> {
    use crate::input::{ConnectionState, Input, InputConfig, InputEvent};
    use std::sync::atomic::{AtomicBool, Ordering};
    let input = Arc::new(Input::open(InputConfig {
        receive_video: false,
        audio_channels: Some(wanted.clone()),
        lossless_audio: cfg.lossless,
        secure: Some(node.secure_config()),
        link: Some(node.link_config()),
        // The transmitter's "who listens" shows what the receiver is (§A.16).
        kind: Some(rx.kind()),
        identify: cfg.identify,
        mdns_fallback: cfg.mdns_fallback.clone(),
        ..InputConfig::new(tx)
    })?);
    let map = Arc::new(Mutex::new(map));
    let seen = Arc::new(Mutex::new(TxSeen {
        since: Some(std::time::Instant::now()),
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let (input, map, seen, stop, tx) = (
            input.clone(),
            map.clone(),
            seen.clone(),
            stop.clone(),
            tx.to_owned(),
        );
        let latency = rx.latency.clone();
        crate::log::later_ready();
        std::thread::Builder::new()
            .name("idn-router-rx".into())
            .spawn(move || {
                // (The handler works on the sound on this thread.)
                idn_common::rt::flush_denormals();
                let mut block_map: Vec<(usize, u16)> = Vec::new();
                // The routed channels with sound in a block (reused).
                let mut loud: Vec<u16> = Vec::new();
                // With IDN_ROUTING_LOG=1, every 10 s while sound flows, a line on what
                // arrives: the source channels the blocks hold, where they go, and each
                // one's peak.
                let note = idn_common::switches::on("IDN_ROUTING_LOG");
                let (mut next_note, mut peaks) = (std::time::Instant::now(), Vec::<f32>::new());
                // Real-time on every path: arrivals handed on late eat the delay they are
                // played at, and the handler may share a short lock with the other routes'
                // threads (one at normal priority, set aside while it held it, kept the
                // real-time ones waiting).
                // Where RealtimeKit has to be asked, another thread asks: this one receives.
                {
                    let tx = tx.clone();
                    idn_common::rt::audio_this_thread_then(move |got| {
                        crate::log::log_later(format!(
                            "audio route from {tx}: real-time thread {}",
                            if got { "on" } else { "not allowed" }
                        ));
                    });
                }
                let mut pause = idn_common::pause::Pause::new();
                // When an identify request was last passed on: at most one a second.
                let mut identify_at: Option<std::time::Instant> = None;
                // The transmitter's metadata passed on, within its limits.
                let mut metadata = MetadataLimit::default();
                // Sound the input dropped as this thread was held up past its queue: when it
                // was last looked at, and the blocks said so far.
                let (mut drops_at, mut drops) = (std::time::Instant::now(), 0);
                while !stop.load(Ordering::Relaxed) {
                    // (A flood of packets must not keep a real-time thread from blocking.)
                    pause.turn();
                    // The transmitter asked this receiver to identify itself (§E.29): passed
                    // on (and logged) at most once a second, the others dropped.
                    if let Some(identify) = input.take_identify()
                        && identify_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                    {
                        identify_at = Some(std::time::Instant::now());
                        crate::log::log_later(format!(
                            "audio route from {tx}: asked to identify this receiver ({} s{})",
                            identify.seconds,
                            if identify.tone { ", tone" } else { "" }
                        ));
                        cb(RouterEvent::Identify { tx: &tx, identify });
                    }
                    // Metadata held back over the rate, once the second has room.
                    while let Some(xml) = metadata.due(std::time::Instant::now()) {
                        cb(RouterEvent::Metadata { tx: &tx, xml: &xml });
                    }
                    if drops_at.elapsed() >= DROPS_EVERY {
                        drops_at = std::time::Instant::now();
                        let st = input.stats();
                        let now = st.dropped.saturating_sub(st.video_dropped);
                        if now > drops {
                            crate::log::log_later(format!(
                                "audio route from {tx}: {} blocks of sound dropped, not taken in time",
                                now - drops
                            ));
                            drops = now;
                        }
                    }
                    match input.recv(Duration::from_millis(100)) {
                        Some(InputEvent::Audio(a)) => {
                            // Which source channel each block channel is (§E.21.3).
                            let (held, of) = match crate::ext::parse_channels_metadata(a.header.metadata.as_deref()) {
                                Some((l, of)) => (Some(l), Some(of)),
                                None => (None, None),
                            };
                            block_map.clear();
                            // (Locked once a block, not once a channel.)
                            let map = map.lock_ok();
                            for (i, _) in a.channels.iter().enumerate() {
                                let src = match &held {
                                    Some(l) => match l.get(i) {
                                        Some(&c) => c,
                                        None => continue,
                                    },
                                    None => i as u16,
                                };
                                for &(t, r) in map.iter() {
                                    if t == src {
                                        block_map.push((i, r));
                                    }
                                }
                            }
                            drop(map);
                            {
                                // Which routed channels have sound (stopping at the first
                                // loud sample of each; a source channel routed to several
                                // looked at once: the map holds each one's together), before
                                // taking the lock.
                                let mut prev: Option<(usize, bool)> = None;
                                loud.clear();
                                for &(i, r) in &block_map {
                                    let l = match prev {
                                        Some((p, l)) if p == i => l,
                                        _ => {
                                            let l = a.channels[i].iter().any(|v| v.abs() > SIGNAL);
                                            prev = Some((i, l));
                                            l
                                        }
                                    };
                                    if l {
                                        loud.push(r);
                                    }
                                }
                                let now = std::time::Instant::now();
                                let mut s = seen.lock_ok();
                                s.last_audio = Some(now);
                                s.lost = false;
                                s.via = a.via;
                                s.channels = of.or(held.is_none().then_some(a.channels.len()));
                                for &r in &loud {
                                    s.heard.insert(r, now);
                                }
                            }
                            peaks.resize(if note { a.channels.len() } else { 0 }, 0.0);
                            for (p, c) in peaks.iter_mut().zip(&a.channels) {
                                *p = c.iter().fold(*p, |m, v| m.max(v.abs()));
                            }
                            if note && std::time::Instant::now() >= next_note {
                                crate::log::log_later(format!(
                                    "routing: {tx}: block holds source channels {} of {}, to receiver channels {:?}, peaks {:?}",
                                    held.as_ref().map_or("all".to_owned(), |l| crate::ext::channel_list(l)),
                                    of.unwrap_or(a.channels.len()),
                                    block_map,
                                    peaks.iter().map(|p| (p * 1000.0).round() / 1000.0).collect::<Vec<_>>()
                                ));
                                peaks.clear();
                                next_note = std::time::Instant::now() + Duration::from_secs(10);
                            }
                            if !block_map.is_empty() {
                                cb(RouterEvent::Block(RoutedBlock {
                                    tx: &tx,
                                    audio: &a,
                                    map: &block_map,
                                    numbers: held.as_deref(),
                                    latency_ms: Some(latency.load(Ordering::Relaxed))
                                        .filter(|&ms| ms > 0),
                                }));
                            }
                        }
                        Some(InputEvent::Metadata { xml, .. }) => {
                            if metadata.pass(std::time::Instant::now(), &xml) {
                                cb(RouterEvent::Metadata { tx: &tx, xml: &xml });
                            }
                        }
                        Some(InputEvent::State(ConnectionState::Lost(why))) => {
                            // (Said once a loss: the input's own lines aren't passed on,
                            // and a route that went and came back left no trace.)
                            if !std::mem::replace(&mut seen.lock_ok().lost, true) {
                                crate::log::log_later(format!("routing: {tx}: lost ({why})"));
                            }
                        }
                        Some(InputEvent::State(
                            ConnectionState::Connected(addr) | ConnectionState::Routed { addr, .. },
                        )) => {
                            if std::mem::replace(&mut seen.lock_ok().lost, false) {
                                crate::log::log_later(format!("routing: {tx}: back"));
                            }
                            if note {
                                let path = idn_common::net::path_to(addr.ip());
                                crate::log::log_later(format!("routing: {tx}: path {}", path.name()));
                            }
                            cb(RouterEvent::Connected(&tx));
                        }
                        _ => {}
                    }
                }
            })?
    };
    Ok(TxLane {
        input,
        wanted,
        map,
        seen,
        _worker: idn_common::worker::Worker::from_parts(stop, thread),
    })
}
