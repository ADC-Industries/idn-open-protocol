//! The program's side: a routable receiver it offers ([`AudioReceiver`]).

use super::*;
use idn_common::sync::LockOk as _;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------------------------------
// The program's side.

/// A routable receiver this program offers (§A.3); withdrawn when dropped.
pub struct AudioReceiver {
    name: String,
    channels: u16,
    labels: Vec<String>,
    kind: ReceiverKind,
    reg: super::super::Registration,
    routes: Arc<Mutex<Vec<Route>>>,
    changes: Mutex<mpsc::Receiver<Vec<Route>>>,
    /// The latency the site set (§A.12), ms; 0: none (the program's own).
    pub(super) latency: Arc<std::sync::atomic::AtomicU32>,
    /// The site's floor for its sync group (§A.14), ms; 0: none.
    floor: Arc<std::sync::atomic::AtomicU32>,
    /// How each transmitter's sound is played, when the program says ([`playouts_from`]):
    /// goes to the Node with the routes' states.
    ///
    /// [`playouts_from`]: Self::playouts_from
    playouts: Mutex<Option<PlayoutsOf>>,
    /// What it needs, when the program says ([`need_from`]).
    ///
    /// [`need_from`]: Self::need_from
    need: Mutex<Option<NeedOf>>,
}

/// A transmitter's playout (`HOST (name)` → its figures, `None` while it has none).
type PlayoutsOf = Box<dyn Fn(&str) -> Option<RoutePlayout> + Send + Sync>;

/// The site's floor (ms, `None`: none) → what the receiver needs, ms.
type NeedOf = Box<dyn Fn(Option<u32>) -> Option<u32> + Send + Sync>;

impl std::fmt::Debug for AudioReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AudioReceiver({}, {} ch)", self.name, self.channels)
    }
}

impl AudioReceiver {
    /// Offers receiver `name` with `channels` channels (1–256) and optional labels on
    /// this machine's Node. Fails if the Node refuses (another program offers that name).
    /// Its kind isn't said ([`ReceiverKind::Other`]); see [`register_as`](Self::register_as).
    pub fn register(
        node: &super::super::Node,
        name: &str,
        channels: u16,
        labels: &[String],
    ) -> io::Result<AudioReceiver> {
        Self::register_as(node, name, channels, labels, ReceiverKind::Other)
    }

    /// [`register`](Self::register), saying what the receiver is (§A.16: shown in the
    /// matrix and in each transmitter's "who receives me").
    pub fn register_as(
        node: &super::super::Node,
        name: &str,
        channels: u16,
        labels: &[String],
        kind: ReceiverKind,
    ) -> io::Result<AudioReceiver> {
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a receiver has 1 to 256 channels",
            ));
        }
        let conn = node.conn.clone();
        let routes: Arc<Mutex<Vec<Route>>> = Arc::default();
        let latency: Arc<std::sync::atomic::AtomicU32> = Arc::default();
        let floor: Arc<std::sync::atomic::AtomicU32> = Arc::default();
        let set_latency =
            |l: &std::sync::atomic::AtomicU32, f: &std::sync::atomic::AtomicU32, e: &Element| {
                l.store(
                    parse_latency(e.attr("latency_ms")).unwrap_or(0),
                    std::sync::atomic::Ordering::Relaxed,
                );
                f.store(
                    parse_latency(e.attr("floor_ms")).unwrap_or(0),
                    std::sync::atomic::Ordering::Relaxed,
                );
            };
        let (tx, rx) = mpsc::channel();
        // Routes arrive as events: at registration (again after the Node restarts) and at
        // every change (a latency change too).
        {
            let (routes, latency, fl) = (routes.clone(), latency.clone(), floor.clone());
            let watching = conn.watch_routes(name, move |e| {
                set_latency(&latency, &fl, e);
                let r = parse_routes(e);
                *routes.lock_ok() = r.clone();
                let _ = tx.send(r);
            });
            if !watching {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("a receiver named \"{name}\" is registered here already"),
                ));
            }
        }
        let mut e = Element::new("register")
            .with_attr("kind", "audio_rx")
            .with_attr("name", name)
            .with_attr("channels", &channels.to_string());
        if kind != ReceiverKind::Other {
            e = e.with_attr("rx_kind", kind.name());
        }
        if !labels.is_empty() {
            e = e.with_attr("labels", &labels_attr(labels));
        }
        let reg = match super::super::register_element(&conn, e) {
            // (The routes came as an event before the answer. The answer's own aren't taken:
            // a change told between the two was put back to them.)
            Ok((reg, _)) => reg,
            Err(e) => {
                conn.unwatch_routes(name);
                return Err(e);
            }
        };
        Ok(AudioReceiver {
            name: name.to_owned(),
            channels,
            labels: labels.to_vec(),
            kind,
            reg,
            routes,
            changes: Mutex::new(rx),
            latency,
            floor,
            playouts: Mutex::new(None),
            need: Mutex::new(None),
        })
    }

    /// Where its [`Router`](super::Router) finds how each transmitter's sound is played: its
    /// delay, what its path needs and what was missing then go to the Node with the route's
    /// state, for the Node's and the Site Manager's pages. `f` is called on the router's
    /// thread at most every 250 ms per transmitter: it must not block long.
    pub fn playouts_from(&self, f: impl Fn(&str) -> Option<RoutePlayout> + Send + Sync + 'static) {
        *self.playouts.lock_ok() = Some(Box::new(f));
    }

    /// Transmitter `tx`'s playout, when the program said where to find it.
    pub(super) fn playout_of(&self, tx: &str) -> Option<RoutePlayout> {
        let playouts = self.playouts.lock_ok();
        playouts.as_ref()?(tx)
    }

    /// What this receiver needs and how it follows the site's floor (§A.14): `f` is given
    /// the floor in ms (`None`: none) and gives the delay the receiver needs by itself in
    /// ms, without the floor (`None`: nothing to say). The router tells the site, which sets
    /// the floor of its sync group by it, so that receivers of the same transmitters on
    /// other machines play in line. Called on the router's thread every 250 ms; it must not
    /// block long.
    pub fn need_from(&self, f: impl Fn(Option<u32>) -> Option<u32> + Send + Sync + 'static) {
        *self.need.lock_ok() = Some(Box::new(f));
    }

    /// What the receiver needs, ms, with the site's floor told to it.
    pub(super) fn sync_need(&self) -> Option<u32> {
        let need = self.need.lock_ok();
        need.as_ref()?(self.floor_ms())
    }

    /// The floor the site set for this receiver's sync group (§A.14), ms; `None`: none.
    pub fn floor_ms(&self) -> Option<u32> {
        Some(self.floor.load(std::sync::atomic::Ordering::Relaxed)).filter(|&ms| ms > 0)
    }

    /// The latency the site set for this receiver (§A.12), in ms; `None`: the program's
    /// own. Its blocks say it as it changes ([`RoutedBlock::latency_ms`]).
    pub fn latency_ms(&self) -> Option<u32> {
        Some(self.latency.load(std::sync::atomic::Ordering::Relaxed)).filter(|&ms| ms > 0)
    }

    /// The receiver's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Its channel count.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Its channel labels (may be empty).
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// What it is, as registered ([`register_as`](Self::register_as)).
    pub fn kind(&self) -> ReceiverKind {
        self.kind
    }

    /// The current routes, by receiver channel.
    pub fn routes(&self) -> Vec<Route> {
        self.routes.lock_ok().clone()
    }

    /// Waits up to `timeout` for the routes to change; the new routes if they did. Once no
    /// change can come any more (the Node connection's watch is gone) it still waits the
    /// whole `timeout`, so a loop around it does not spin.
    pub fn wait_change(&self, timeout: Duration) -> Option<Vec<Route>> {
        let rx = self.changes.lock_ok();
        let mut latest = match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(rx);
                std::thread::sleep(timeout);
                return None;
            }
        };
        while let Ok(r) = rx.try_recv() {
            latest = r;
        }
        Some(latest)
    }

    /// Tells the Node how each routed channel is doing (shown in the Site Manager).
    pub fn report(&self, states: &[(u16, RouteState)]) {
        let states: Vec<_> = states.iter().map(|&(ch, st)| (ch, st, false, "")).collect();
        self.report_need(&states, None, &BTreeMap::new());
    }

    /// [`report`](Self::report) with what the receiver needs (§A.14), which routes have a
    /// signal arriving (§A.15), the transport each one's sound came by (§A.16; `""`: none
    /// yet), and how the channels are played whose playout is known
    /// ([`with_playout`](super::with_playout)).
    pub(super) fn report_need(
        &self,
        states: &[(u16, RouteState, bool, &'static str)],
        need_ms: Option<u32>,
        playouts: &BTreeMap<u16, RoutePlayout>,
    ) {
        let mut e = Element::new("route_state").with_attr("receiver", &self.name);
        if let Some(n) = need_ms {
            e = e.with_attr("need_ms", &n.to_string());
        }
        for (ch, st, sig, via) in states {
            let mut c = Element::new("ch")
                .with_attr("n", &ch.to_string())
                .with_attr("state", st.name());
            if *sig {
                c = c.with_attr("sig", "1");
            }
            if !via.is_empty() {
                c = c.with_attr("via", via);
            }
            if let Some(p) = playouts.get(ch) {
                c = super::with_playout(c, p);
            }
            e = e.with_child(c);
        }
        self.reg.send(e);
    }
}

impl Drop for AudioReceiver {
    fn drop(&mut self) {
        if let Some(c) = self.reg.conn.upgrade() {
            c.unwatch_routes(&self.name);
        }
    }
}
