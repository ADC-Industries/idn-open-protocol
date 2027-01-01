//! OSC control (spec/extensions/idn-mixer.md §M.16): Open Sound Control 1.0 over UDP, for
//! tablet apps (TouchOSC, Open Stage Control), show controllers and scripts.
//!
//! An address is a path into the desk's settings, from 1: `/ch/3/fader -6.0`,
//! `/ch/3/eq/2/gain 3.0`, `/aux/1/mute 1`, `/ch/5/sends/2/level -10`. A value takes the
//! setting's own type (an on/off setting takes 0/1, T/F or a float a button sends); a
//! fader or send level also has `/travel` (0…1 of the panel's fader law). An address
//! with no arguments is a query: the reply has every value under it. `/subscribe`
//! (again within 10 s to stay) sends back each change made anywhere (changes made faster
//! than [`PUSH_EVERY`] go together); `/subscribe "meters"` the meters as well, ten times
//! a second. Everything sent to one address, answers and pushes alike, is held to its
//! budget ([`ANSWER_BYTES_PER_S`]); a query takes from it whatever it finds, one packet
//! has at most 256 messages done, and one address at most four subscriptions.
//! `/ch/N/preamp/gain`, `…/phantom` and `…/invert` are the X32 preamp behind channel N
//! (§M.23.1: the `preamp` command, not a desk setting; `invert` is the X32 polarity, on the
//! X32's own channel strip).
//!
//! What a packet's messages change is one change of the desk, from one sample, and so is
//! what several packets change that came while the desk was busy with the one before. Of a
//! setting that came again meanwhile the newest value is done ([`Waiting`]).
//!
//! A command that may wait on a disk (`record_start`, `record_stop`) is done behind the
//! messages after it, and refused, it is answered then.
//!
//! Who is on the port (§M.38): each sender listened to, from its first message until
//! the desk's `osc_client_keep_s` after its last (or while it subscribes), and the
//! senders refused, the 16 heard last; `osc_clients` lists them, the state's `osc` counts
//! them, and `osc_client` events say who joined, left, subscribed or unsubscribed.
//!
//! [`decode`] and [`encode`] are the wire format (tested on their own); [`Osc`] serves a
//! [`Console`] on a UDP port.

use crate::engine::{Console, turn_of};
use crate::surface::{db_to_travel, travel_to_db};
use idn_common::line::{Full, Line};
use idn_common::sync::LockOk as _;
use idn_web::engine::Turn;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub use idn_open_protocol::osc::{Arg, Message, PACKET, decode, encode, packets};

mod address;
mod clients;
mod waiting;
use address::*;
pub use address::{OSC_COMMANDS, command_for, flatten, query};
pub(crate) use clients::Port;
use clients::*;
pub use clients::{ANSWER_BURST, ANSWER_BYTES_PER_S};
use waiting::{Packet, Waiting};

/// How long a subscription lasts without being renewed.
pub const SUBSCRIPTION: Duration = Duration::from_secs(10);

/// The shortest time between two pushes of changes to subscribers, unless
/// `IDN_OSC_PUSH_MS` says otherwise (10 to 1000 ms): changes made faster (a fader ride)
/// go out together, the newest value of each.
pub const PUSH_EVERY: Duration = Duration::from_millis(50);

/// The push interval from `IDN_OSC_PUSH_MS`'s value (`None`: not set).
fn push_every(set: Option<String>) -> Duration {
    set.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(10, 1000)))
        .unwrap_or(PUSH_EVERY)
}

/// Every value OSC can reach, by address.
type Flat = HashMap<String, Value>;

/// What `now` has that `before` hasn't, or has otherwise (by address).
fn changes(before: &Flat, now: &Flat) -> Vec<(String, Value)> {
    now.iter()
        .filter(|(a, v)| before.get(*a) != Some(v))
        .map(|(a, v)| (a.clone(), v.clone()))
        .collect()
}

/// What the out thread keeps between rounds. The settings are flattened
/// again only when the desk's version moved; what changed waits for each subscriber in a
/// list of its own, the newest value of each address, until it is sent: changes made
/// faster than the push interval go together, and a push held back by the address's
/// budget goes once the budget is back, nothing lost.
#[derive(Default)]
struct Pusher {
    /// The settings as last flattened, and at which version; `None` while no one
    /// subscribes (a new subscriber is sent everything when it subscribes).
    flat: Option<(u64, Flat)>,
    /// The X32 preamps as last read (not in the settings, nor in the desk's version).
    preamps: Flat,
    /// What each subscriber is still to be sent.
    pending: HashMap<SocketAddr, BTreeMap<String, Value>>,
    /// New subscribers and the desk each was sent whole, for the next round.
    welcomes: Vec<(SocketAddr, Arc<Value>, Flat)>,
}

impl Pusher {
    /// No one subscribes: nothing kept.
    fn clear(&mut self) {
        *self = Pusher::default();
    }

    /// `to` subscribed and was sent the desk whole, `settings` and `preamps`: the next
    /// round sends it what changed since (the first round took the desk as it found it,
    /// and a change made between the two went to no one).
    fn welcome(&mut self, to: SocketAddr, settings: Arc<Value>, preamps: Flat) {
        self.welcomes.push((to, settings, preamps));
    }

    /// Takes the desk at `version` (`settings` read only if the version moved since last
    /// time) and the preamps now, and lists what changed for each of `subs` (those no
    /// longer subscribed are let go).
    fn update(
        &mut self,
        subs: &[SocketAddr],
        version: u64,
        settings: impl FnOnce() -> Arc<Value>,
        preamps: Flat,
    ) {
        self.pending.retain(|to, _| subs.contains(to));
        let primed = self.flat.is_some();
        let welcomes = std::mem::take(&mut self.welcomes);
        let mut changed = Vec::new();
        // (Read again for a new subscriber too: what it was sent is never newer than the
        // desk read now.)
        if !welcomes.is_empty() || self.flat.as_ref().is_none_or(|(v, _)| *v != version) {
            let now: Flat = flatten(&settings()).into_iter().collect();
            if let Some((_, before)) = &self.flat {
                changed = changes(before, &now);
            }
            self.flat = Some((version, now));
        }
        if primed {
            changed.extend(changes(&self.preamps, &preamps));
        }
        // Each new subscriber: what changed since the desk it was sent.
        if let Some((_, now)) = &self.flat {
            for (to, sent, sent_preamps) in welcomes {
                if !subs.contains(&to) {
                    continue;
                }
                let before: Flat = flatten(&sent).into_iter().collect();
                let mut since = changes(&before, now);
                since.extend(changes(&sent_preamps, &preamps));
                if !since.is_empty() {
                    self.pending.entry(to).or_default().extend(since);
                }
            }
        }
        self.preamps = preamps;
        if changed.is_empty() {
            return;
        }
        for to in subs {
            self.pending
                .entry(*to)
                .or_default()
                .extend(changed.iter().cloned());
        }
    }

    /// Sends what waits, by `send` (false: not sent now, kept for the next round);
    /// whether anything went.
    fn flush(&mut self, mut send: impl FnMut(SocketAddr, &[Message]) -> bool) -> bool {
        let mut sent = false;
        for (to, list) in &mut self.pending {
            if list.is_empty() {
                continue;
            }
            let msgs: Vec<Message> = list
                .iter()
                .filter_map(|(a, v)| Some(Message::new(a.clone(), vec![arg_of(v)?])))
                .collect();
            if send(*to, &msgs) {
                list.clear();
                sent = true;
            }
        }
        sent
    }
}

/// The meters as OSC: each channel's level after its fader (peak dBFS), each desk
/// output's, and the main mix's loudness (momentary, short-term, integrated LUFS).
fn meter_messages(m: &Value) -> Vec<Message> {
    let floats = |key: &str, i: usize| -> Vec<Arg> {
        m[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|v| Arg::Float(v[i].as_f64().unwrap_or(-144.0) as f32))
                    .collect()
            })
            .unwrap_or_default()
    };
    let lufs = m["lufs"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| Arg::Float(v.as_f64().unwrap_or(-144.0) as f32))
                .collect()
        })
        .unwrap_or_default();
    vec![
        Message::new("/meters/ch", floats("ch", 2)),
        Message::new("/meters/out", floats("out", 0)),
        Message::new("/meters/lufs", lufs),
    ]
}

/// The out thread: each change, from anywhere, to the subscribers; the meters to those
/// who asked. At most one push of changes each push interval ([`PUSH_EVERY`]); each
/// within the subscriber's address's budget, as answers are ([`Pusher`]).
fn push_loop(sh: &Shared) {
    let every = push_every(idn_common::switches::value("IDN_OSC_PUSH_MS"));
    let mut version = 0;
    let mut pusher = Pusher::default();
    let mut pushed_at: Option<Instant> = None;
    let mut meters_at = Instant::now();
    let mut swept_at: Option<Instant> = None;
    while !sh.stop.load(Ordering::Relaxed) {
        version = sh.console.wait_change(version, Duration::from_millis(100));
        // Subscriptions run out, senders forgotten (§M.38): looked at ten times a second
        // at most.
        if swept_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(100)) {
            let now = Instant::now();
            swept_at = Some(now);
            sh.sweep(now, sh.console.osc_client_keep());
        }
        // A change sooner than the push interval after the last push waits for it, with
        // whatever else changes meanwhile.
        if let Some(at) = pushed_at {
            let wait = every.saturating_sub(at.elapsed());
            if !wait.is_zero() {
                std::thread::sleep(wait);
                version = sh.console.version();
            }
        }
        let subs: Vec<(SocketAddr, bool)> = {
            let mut list = sh.subscribers.lock_ok();
            let now = Instant::now();
            // (One run out since the last sweep is let go, and said, at the next.)
            let on = list.iter_mut().filter(|s| s.until > now);
            // New subscribers: the desk each was sent, for its first changes.
            on.map(|s| {
                if let Some((settings, preamps)) = s.welcome.take() {
                    pusher.welcome(s.to, settings, preamps);
                }
                (s.to, s.meters)
            })
            .collect()
        };
        if subs.is_empty() {
            pusher.clear();
            pushed_at = None;
            continue;
        }
        let to: Vec<SocketAddr> = subs.iter().map(|s| s.0).collect();
        // (The preamps are read each round: an X32's own changes don't move the desk's
        // version. None without an X32.)
        pusher.update(
            &to,
            version,
            || sh.settings(),
            sh.console.preamp_osc().into_iter().collect(),
        );
        let now = Instant::now();
        if pusher.flush(|to, msgs| sh.send(to, msgs, now)) {
            pushed_at = Some(now);
        }
        if meters_at.elapsed() >= Duration::from_millis(100) {
            meters_at = Instant::now();
            if subs.iter().any(|s| s.1) {
                let m = meter_messages(&sh.console.meters());
                for (to, _) in subs.iter().filter(|s| s.1) {
                    sh.send(*to, &m, meters_at);
                }
            }
        }
    }
}

/// OSC control on a UDP port; stopped when dropped.
pub struct Osc {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
    port: u16,
}

impl Osc {
    /// Listens on `port` (all interfaces; 0: any free one). `allow`: the only senders
    /// listened to (empty: any on this network — loopback, private and link-local
    /// addresses). OSC has no password and no encryption: with an empty list every
    /// machine on the network can move the desk, and an address on the list can be forged.
    /// A separate network for control is what keeps others out.
    pub fn start(console: Arc<Console>, port: u16, allow: Vec<IpAddr>) -> Result<Osc, String> {
        let socket =
            UdpSocket::bind(("0.0.0.0", port)).map_err(|e| format!("OSC port {port}: {e}"))?;
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .map_err(|e| e.to_string())?;
        // (As much room as the system gives, for the moments the reading thread isn't run.)
        let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(1 << 20);
        let port = socket.local_addr().map_err(|e| e.to_string())?.port();
        let shared = Shared::new(console, socket, port, allow);
        let rx = {
            let sh = shared.clone();
            std::thread::Builder::new()
                .name("idn-mixer-osc-in".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 65536];
                    while !sh.stop.load(Ordering::Relaxed) {
                        let Some((n, from)) = idn_common::net::recv_or_wait(&sh.socket, &mut buf)
                        else {
                            continue;
                        };
                        if !listened_to(&sh.allow, from.ip()) {
                            sh.refused(from.ip(), Instant::now());
                            continue;
                        }
                        match decode(&buf[..n]) {
                            Ok(msgs) => sh.arrived(from, msgs),
                            Err(e) => {
                                sh.heard(from, None, Instant::now());
                                sh.answer(from, &[Message::new("/error", vec![Arg::Str(e)])]);
                            }
                        }
                    }
                })
                .map_err(|e| e.to_string())?
        };
        let doing = {
            let sh = shared.clone();
            std::thread::Builder::new()
                .name("idn-mixer-osc".into())
                .spawn(move || {
                    while !sh.stop.load(Ordering::Relaxed) {
                        let packets = sh.waiting.take(Duration::from_millis(200));
                        if !packets.is_empty() {
                            sh.packets(&packets);
                        }
                    }
                })
                .map_err(|e| e.to_string())?
        };
        // Each change, from anywhere, to the subscribers; the meters to those who asked.
        let tx = {
            let sh = shared.clone();
            std::thread::Builder::new()
                .name("idn-mixer-osc-out".into())
                .spawn(move || push_loop(&sh))
                .map_err(|e| e.to_string())?
        };
        // Who is on it, for the desk (§M.38).
        shared.console.osc_port().attach(&shared);
        shared.console.touch();
        Ok(Osc {
            shared,
            threads: vec![rx, doing, tx],
            port,
        })
    }

    /// The UDP port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Osc {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.shared.behind.end();
        self.shared.console.osc_port().detach(&self.shared);
        self.shared.console.touch();
    }
}

#[cfg(test)]
mod tests;
