//! The receive side (idn-aoip-device.md §6.5–§7): the receive channels' subscriptions
//! turned into flows. Each pass (every 2 s, or at once when a subscription changes) looks
//! the transmitters' channels up on mDNS, plans with [`idn_aoip_device::receiver::plan`],
//! sets up, joins and stops flows, drops lost ones, and sets each channel's status (a
//! notification when one moves).

use idn_aoip_device::device::Device;
use idn_aoip_device::engine::{self, Engine, RxRun};
use idn_aoip_device::flowctl::{self, Setup};
use idn_aoip_device::flows::RxFlow;
use idn_aoip_device::mdns;
use idn_aoip_device::receiver::{
    self, Action, BundleInfo, ChanInfo, Flow, Kind, RESOLVE_EVERY, Want,
};
use idn_aoip_device::server::Server;
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// The receive ports advertised (idn-aoip-device.md §5.7, 0x3300: 14336–14591): unicast
/// flows bind inside them.
const RX_PORTS: std::ops::RangeInclusive<u16> = 14336..=14591;

/// A line about subscribing, stamped with the wall-clock time in ms (a lab check: to time
/// each step against a capture).
fn log(line: &str) {
    let ms = idn_common::epoch::millis();
    println!("subscribe [{}.{:03}]: {line}", ms / 1000, ms % 1000);
}

/// When a lookup that found nothing is tried again: after 1, 2, 4 s, then every 9 s.
fn retry_after(misses: u32) -> Duration {
    if misses >= 4 {
        RESOLVE_EVERY
    } else {
        Duration::from_secs(1u64 << misses.saturating_sub(1))
    }
}

/// Each looked-up channel, by (device, channel): when, what was found, and how many misses
/// in a row.
type Resolved = BTreeMap<(String, String), (Instant, Option<ChanInfo>, u32)>;

/// A plan's slots: each resolved receive channel's flow and slot.
type PlanSlots = BTreeMap<usize, Place>;

/// A flow's number and a slot in it.
type Place = (u16, usize);

/// A lookup held back for the longest wait (as after a 4th miss): what it found is used, or
/// it is looked up again, only then.
fn hold_lookup(resolved: &mut Resolved, key: &(String, String), now: Instant) {
    if let Some(e) = resolved.get_mut(key) {
        e.0 = now;
        e.2 = e.2.max(4);
    }
}

/// Whether the channel `info` tells of comes in flow `f` of its device.
fn in_flow(info: Option<&ChanInfo>, f: &Flow) -> bool {
    info.is_some_and(|i| match &f.kind {
        Kind::Multicast { bundle, .. } => i.bundle.is_some_and(|(b, _)| b == *bundle),
        Kind::Unicast { .. } => f.slots.contains(&i.id),
    })
}

/// The receive channels (1-based, in order) the plan puts in flow `number`.
fn rxs_in(slots: &PlanSlots, number: u16) -> Vec<usize> {
    slots
        .iter()
        .filter(|(_, (n, _))| *n == number)
        .map(|(rx, _)| *rx)
        .collect()
}

/// Flow `number`'s `len` slots, each with the receive channels the plan puts there; and the
/// channels the plan puts past the last slot.
fn flow_slots(slots: &PlanSlots, number: u16, len: usize) -> (Vec<Vec<usize>>, Vec<usize>) {
    let mut map = vec![Vec::new(); len];
    let mut past = Vec::new();
    for (&rx, &(n, s)) in slots {
        if n == number {
            match map.get_mut(s) {
                Some(m) => m.push(rx),
                None => past.push(rx),
            }
        }
    }
    (map, past)
}

/// A latency in ns as frames at `rate`.
fn frames(ns: u32, rate: u32) -> u64 {
    u64::from(ns) * u64::from(rate) / 1_000_000_000
}

/// A socket for a unicast receive flow: a port in the advertised ranges, else any.
/// Its keepalives go to the sender from it, so it is kept from reading a gone sender's
/// "port unreachable" as errors on Windows ([`engine::no_udp_resets`]).
fn rx_socket(ip: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let s = RX_PORTS
        .into_iter()
        .find_map(|p| UdpSocket::bind((ip, p)).ok())
        .map_or_else(|| UdpSocket::bind((ip, 0)), Ok)?;
    engine::no_udp_resets(&s);
    Ok(s)
}

/// A socket joined to a multicast group on the interface.
fn group_socket(ip: Ipv4Addr, group: Ipv4Addr, port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    // Only this socket's own group: every multicast flow is on the media port, and Linux
    // otherwise hands a socket every group any socket on the machine joined (
    // two joined flows took each other's packets). Windows filters already.
    #[cfg(target_os = "linux")]
    s.set_multicast_all_v4(false)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    s.join_multicast_v4(&group, &ip)?;
    Ok(s.into())
}

/// One flow-control request from a fresh socket, its reply within 3 s (§6.1): only from the
/// address asked.
fn ask(ip: Ipv4Addr, to: SocketAddr, req: &[u8], opcode: u16) -> Option<(u16, Vec<u8>)> {
    let s = UdpSocket::bind((ip, 0)).ok()?;
    s.send_to(req, to).ok()?;
    let seq = u16::from_be_bytes([req[4], req[5]]);
    let until = Instant::now() + Duration::from_secs(3);
    let mut buf = [0u8; 2048];
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        s.set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .ok()?;
        let (n, from) = s.recv_from(&mut buf).ok()?;
        if from.ip() == to.ip()
            && let Some((r, body)) = flowctl::parse_reply(&buf[..n], seq, opcode)
        {
            return Some((r, body.to_vec()));
        }
    }
    None
}

/// The receive side's state.
pub struct Subscriber {
    pub server: Arc<Server>,
    pub engine: Arc<Engine>,
    pub ip: Ipv4Addr,
    pub stop: Arc<AtomicBool>,
}

impl Subscriber {
    /// Runs until `stop`; `wake` hurries the next pass (a subscription changed).
    pub fn run(self, wake: Receiver<()>) {
        let mut r = Receiving::new();
        while !self.stop.load(Ordering::Relaxed) {
            let _ = wake.recv_timeout(r.pass_every);
            r.pass(&self);
        }
    }
}

/// What the receive side keeps from one pass to the next.
struct Receiving {
    flows: BTreeMap<u16, Flow>,
    /// Each looked-up channel: when, what was found, and how many misses in a row (a miss
    /// is tried again after 1, 2, 4 s, then every 9 s: a first miss held a new subscription
    /// 9 s).
    resolved: Resolved,
    /// Each channel's failure: its code.
    failed: BTreeMap<usize, u16>,
    /// What each channel was subscribed to when its failure was kept: a new subscription
    /// starts clean.
    failed_for: BTreeMap<usize, (String, String)>,
    /// Each channel's flow and slot in the last plan, and the (device, channel) it had them
    /// for.
    placed: BTreeMap<usize, (Place, (String, String))>,
    /// The flow-control sequence number.
    seq: u16,
    /// The wait before the next pass.
    pass_every: Duration,
}

impl Receiving {
    fn new() -> Receiving {
        Receiving {
            flows: BTreeMap::new(),
            resolved: BTreeMap::new(),
            failed: BTreeMap::new(),
            failed_for: BTreeMap::new(),
            placed: BTreeMap::new(),
            seq: 0,
            pass_every: Duration::from_secs(2),
        }
    }

    /// One pass, its steps in turn.
    fn pass(&mut self, sub: &Subscriber) {
        let now = Instant::now();
        let dev: Device = sub.server.device.lock_ok().clone();
        let me = sub.server.device.lock_ok().identity.name.clone();
        self.read_last_packets(&sub.engine);
        self.drop_lost(&sub.engine, now);
        let keys = self.subscribed(&dev, &me);
        let lookups = self.to_look_up(&keys, now);
        if !lookups.is_empty() {
            self.look_up(sub.ip, &lookups, now);
        }
        // Each receive channel's (device, channel), for a failed set-up's or join's own
        // retries.
        let key_of: BTreeMap<usize, (String, String)> = keys
            .iter()
            .map(|(rx, d, c)| (*rx, (d.clone(), c.clone())))
            .collect();
        let wants = self.wants(keys, dev.format.rate, now);
        let current: Vec<Flow> = self.flows.values().cloned().collect();
        let p = receiver::plan(&wants, &current, dev.rx.len(), dev.active_latency_ns, now);
        let mut pass = Pass {
            sub,
            dev: &dev,
            me: &me,
            now,
            plan: &p,
            key_of: &key_of,
            flows: &mut self.flows,
            resolved: &mut self.resolved,
            failed: &mut self.failed,
            seq: &mut self.seq,
        };
        for a in &p.actions {
            pass.carry_out(a);
        }
        self.placed = p
            .slots
            .iter()
            .filter(|(_, (n, _))| self.flows.contains_key(n))
            .filter_map(|(rx, place)| Some((*rx, (*place, key_of.get(rx)?.clone()))))
            .collect();
        let rx_flows = self.flow_page(&sub.engine, &p.slots, now);
        let moved = self.set_statuses(&sub.server, &p.slots, rx_flows, now);
        if !moved.is_empty() {
            tell_moved(&sub.server, &moved);
        }
        self.pass_every = self.next_pass();
    }

    /// Packets seen: the flows' last packet from the engine.
    fn read_last_packets(&mut self, engine: &Engine) {
        let rx = engine.rx.lock_ok();
        for f in self.flows.values_mut() {
            if let Some(run) = rx.get(&f.number) {
                f.last_packet = *run.last_packet.lock_ok();
            }
        }
    }

    /// Lost flows dropped; their channels resolved again (§6.7), and only theirs: the
    /// device's other flows may be working (one lookup missed then stopped them all).
    fn drop_lost(&mut self, engine: &Engine, now: Instant) {
        let lost: Vec<u16> = self
            .flows
            .values()
            .filter(|f| f.lost(now))
            .map(|f| f.number)
            .collect();
        for n in lost {
            if let Some(f) = self.flows.remove(&n) {
                // (Its socket closed with the engine's lock let go: the sound thread
                // waited for that.)
                let gone = engine.rx.lock_ok().remove(&n);
                drop(gone);
                self.resolved
                    .retain(|(d, _), (_, info, _)| *d != f.device || !in_flow(info.as_ref(), &f));
                self.placed.retain(|_, ((of, _), _)| *of != n);
            }
        }
    }

    /// Each subscribed channel (1-based) with its device and channel (`.`: this device,
    /// `me`). A failure of what a channel took before is forgotten, and so is each lookup of
    /// what nothing is subscribed to now (an old one was used again on a resubscription, the
    /// wrong channel after renames).
    fn subscribed(&mut self, dev: &Device, me: &str) -> Vec<(usize, String, String)> {
        let mut keys: Vec<(usize, String, String)> = Vec::new();
        for (i, c) in dev.rx.iter().enumerate() {
            let Some(sub) = &c.subscription else {
                self.failed.remove(&(i + 1));
                continue;
            };
            let device = if sub.device == "." {
                me.to_owned()
            } else {
                sub.device.clone()
            };
            let now_for = (device.clone(), sub.channel.clone());
            if self.failed_for.get(&(i + 1)).is_some_and(|f| *f != now_for) {
                self.failed.remove(&(i + 1));
            }
            self.failed_for.insert(i + 1, now_for);
            keys.push((i + 1, device, sub.channel.clone()));
        }
        self.resolved
            .retain(|(d, c), _| keys.iter().any(|(_, kd, kc)| kd == d && kc == c));
        keys
    }

    /// The mDNS lookups due of `keys`: those not found yet, or not tried for their wait.
    fn to_look_up(&self, keys: &[(usize, String, String)], now: Instant) -> Vec<(String, String)> {
        let mut lookups: Vec<(String, String)> = Vec::new();
        for (_, device, channel) in keys {
            let key = (device.clone(), channel.clone());
            // Found and working: kept. Found but its set-up failed (misses set): looked up
            // again after the wait, as one not found (a transmitter that moved stayed failed
            // until a restart).
            let fresh = self.resolved.get(&key).is_some_and(|(at, info, misses)| {
                (info.is_some() && *misses == 0) || now.duration_since(*at) < retry_after(*misses)
            });
            let instance = format!("{channel}@{device}");
            if !fresh && !lookups.iter().any(|(i, _)| *i == instance) {
                lookups.push((instance, "_netaudio-chan".into()));
            }
        }
        lookups
    }

    /// `lookups` asked together, and what each found kept.
    fn look_up(&mut self, ip: Ipv4Addr, lookups: &[(String, String)], now: Instant) {
        let began = Instant::now();
        let found = mdns::resolve_many(ip, lookups, Duration::from_millis(600));
        let n_found = found.iter().filter(|r| r.is_some()).count();
        // Said when something was found or looked up for the first time (not each 9 s retry
        // of a channel that isn't there).
        let first = lookups.iter().any(|(i, _)| {
            i.rsplit_once('@')
                .is_some_and(|(c, d)| !self.resolved.contains_key(&(d.to_owned(), c.to_owned())))
        });
        if n_found > 0 || first {
            log(&format!(
                "looked up {} channel(s) in {} ms: {n_found} found",
                lookups.len(),
                began.elapsed().as_millis()
            ));
        }
        for ((instance, _), r) in lookups.iter().zip(found) {
            let Some((channel, device)) = instance.rsplit_once('@') else {
                continue;
            };
            let info = r.and_then(|r| ChanInfo::from_txt(r.addr, &r.txt));
            self.looked_up((device.to_owned(), channel.to_owned()), info, now);
        }
    }

    /// What `key`'s lookup found kept, or one more miss.
    fn looked_up(&mut self, key: (String, String), info: Option<ChanInfo>, now: Instant) {
        let misses = match (&info, self.resolved.get(&key)) {
            (Some(_), _) => 0,
            (None, Some((_, _, m))) => m + 1,
            (None, None) => 1,
        };
        self.resolved.insert(key, (now, info, misses));
    }

    /// The wants: each of `keys` with what is known of it, this device running at `own` Hz.
    fn wants(&mut self, keys: Vec<(usize, String, String)>, own: u32, now: Instant) -> Vec<Want> {
        keys.into_iter()
            .map(|(rx, device, channel)| {
                let key = (device.clone(), channel);
                let info = self.info_for(rx, &key, own, now);
                // (One that failed has no place: another rate, a set-up refused.)
                let last = self
                    .placed
                    .get(&rx)
                    .filter(|(_, of)| *of == key && !self.failed.contains_key(&rx))
                    .map(|(place, _)| *place);
                Want {
                    rx,
                    device,
                    info,
                    last,
                }
            })
            .collect()
    }

    /// What receive channel `rx` may be set up with now: what its lookup `key` found, unless
    /// that waits or runs at another rate than `own`.
    fn info_for(
        &mut self,
        rx: usize,
        key: &(String, String),
        own: u32,
        now: Instant,
    ) -> Option<ChanInfo> {
        // A set-up refused or not answered (misses set, info kept): asked again only after
        // its wait, not every pass (every 2 s, 3 s waits holding the other channels).
        let info = self
            .resolved
            .get(key)
            .filter(|(at, _, misses)| {
                *misses == 0 || now.duration_since(*at) >= retry_after(*misses)
            })
            .and_then(|(_, i, _)| i.clone());
        // A source at another rate: no flow asked for, its status "formats do not match"
        // (idn-aoip-device.md §1.5); set up again once the rates agree.
        match info
            .as_ref()
            .and_then(|i| i.rate.map(|r| (r, i.bundle.is_some())))
        {
            Some((r, multicast)) if r != own => {
                self.failed.insert(
                    rx,
                    if multicast {
                        receiver::FORMAT_MULTICAST
                    } else {
                        receiver::FORMAT_UNICAST
                    },
                );
                // Looked up again every 9 s (its rate may change: it stayed "formats don't
                // match" for good).
                hold_lookup(&mut self.resolved, key, now);
                return None;
            }
            // Cleared only once a lookup says the rates agree: while one waits (no info) it
            // stays "formats don't match" (it went to Unresolved 8 s of every 10).
            _ if info.is_some()
                && self.failed.get(&rx).is_some_and(|&c| {
                    c == receiver::FORMAT_UNICAST || c == receiver::FORMAT_MULTICAST
                }) =>
            {
                self.failed.remove(&rx);
            }
            _ => {}
        }
        info
    }

    /// The receive flow page, each flow's slots as the plan has them.
    fn flow_page(&self, engine: &Engine, plan: &PlanSlots, now: Instant) -> Vec<RxFlow> {
        let mut rx_flows = Vec::new();
        for f in self.flows.values() {
            let (slots, _) = flow_slots(plan, f.number, f.slots.len().max(1));
            // Channels that came to share a slot since the flow began (§7.3).
            // (Copied before the lock and the old ones let go after it.)
            let mut taken = slots.clone();
            let mut own_port = 0;
            if let Some(run) = engine.rx.lock_ok().get_mut(&f.number) {
                std::mem::swap(&mut run.slots, &mut taken);
                own_port = run.port;
            }
            drop(taken);
            let (port, group) = match &f.kind {
                Kind::Multicast { group, port, .. } => (*port, Some(*group)),
                Kind::Unicast { .. } => (own_port, None),
            };
            rx_flows.push(RxFlow {
                number: f.number,
                port,
                group,
                slots,
                status: if f.receiving(now) { 9 } else { 8 },
                latency_ns: f.latency_ns,
            });
        }
        rx_flows
    }

    /// Each channel's status (§7.2) and the flow page set in the device: the channels whose
    /// status moved.
    fn set_statuses(
        &self,
        server: &Server,
        plan: &PlanSlots,
        rx_flows: Vec<RxFlow>,
        now: Instant,
    ) -> Vec<usize> {
        let mut moved = Vec::new();
        let mut d = server.device.lock_ok();
        for i in 0..d.rx.len() {
            let subscribed = d.rx[i].subscription.is_some();
            let flow = plan.get(&(i + 1)).and_then(|(n, _)| self.flows.get(n));
            let failed = self.failed.get(&(i + 1)).copied();
            let s = receiver::status_of(subscribed, flow, failed, now);
            if d.rx[i].status != s {
                d.rx[i].status = s;
                moved.push(i + 1);
            }
        }
        d.rx_flows = rx_flows;
        moved
    }

    /// The wait before the next pass: a second while a recent miss is to be tried again
    /// soon, 250 ms while a new flow waits for its first packet (its channels then show
    /// receiving at once, not at the next 2 s pass).
    fn next_pass(&self) -> Duration {
        if self.flows.values().any(|f| {
            f.last_packet.is_none()
                && Instant::now().duration_since(f.created) < Duration::from_secs(5)
        }) {
            Duration::from_millis(250)
        } else if self
            .resolved
            .values()
            .any(|(_, i, m)| i.is_none() && *m < 4)
        {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(2)
        }
    }
}

/// The channels `moved` to another status notified, and how all of them are logged.
fn tell_moved(server: &Server, moved: &[usize]) {
    use idn_aoip_device::device::status;
    server.channels_changed(moved);
    let d = server.device.lock_ok();
    let count = |f: &dyn Fn(u32) -> bool| {
        d.rx.iter()
            .filter(|c| c.subscription.is_some() && f(c.status))
            .count()
    };
    // (Counted by status: a failure's code is above "in progress" too, and was counted as
    // receiving.)
    let receiving = count(&|s| s == status::UNICAST || s == status::MULTICAST);
    let waiting = count(&|s| s == status::UNRESOLVED || s == status::IN_PROGRESS);
    let format = count(&|s| s == status::CHANNEL_FORMAT || s == status::BUNDLE_FORMAT);
    let failed = count(&|s| s == status::FAILED || s == status::NO_FLOWS);
    // Not held while it logs (a stalled log pipe stalled the device).
    drop(d);
    log(&format!(
        "{} channel(s) changed status: {receiving} receiving, {waiting} waiting{}{}",
        moved.len(),
        if format > 0 {
            format!(", {format} at another sample rate (formats don't match)")
        } else {
            String::new()
        },
        if failed > 0 {
            format!(", {failed} failed")
        } else {
            String::new()
        },
    ));
}

/// One pass's plan being carried out: what it reads (the subscriber's address and engine,
/// the device as the pass found it, its own name, the pass's time, the plan, each receive
/// channel's lookup key) and the receive side's state it changes (the flows, the lookups,
/// the failures, the flow-control sequence number).
struct Pass<'a> {
    sub: &'a Subscriber,
    dev: &'a Device,
    me: &'a str,
    now: Instant,
    plan: &'a receiver::Plan,
    key_of: &'a BTreeMap<usize, (String, String)>,
    flows: &'a mut BTreeMap<u16, Flow>,
    resolved: &'a mut Resolved,
    failed: &'a mut BTreeMap<usize, u16>,
    seq: &'a mut u16,
}

impl Pass<'_> {
    /// Carries out one of the plan's actions.
    fn carry_out(&mut self, a: &Action) {
        match a {
            Action::Stop { number } => self.stop(*number),
            Action::Setup {
                number,
                device,
                flowctl,
                slots,
                bits,
                fpp,
                latency_ns,
            } => self.setup(*number, device, *flowctl, slots, *bits, *fpp, *latency_ns),
            // The flow is sized as its own TXT says, not by the plan's `slots` (see `join`).
            Action::Join {
                number,
                device,
                bundle,
                slots: _,
            } => self.join(*number, device, *bundle),
        }
    }

    /// The channels' lookups held back for the longest wait (a failed set-up's or join's
    /// channels are tried again then, not every pass).
    fn hold(&mut self, rxs: &[usize]) {
        for rx in rxs {
            if let Some(key) = self.key_of.get(rx) {
                hold_lookup(self.resolved, key, self.now);
            }
        }
    }

    /// Flow `number` stopped: dropped, and a unicast one's transmitter told.
    fn stop(&mut self, number: u16) {
        log(&format!("flow {number}: stopped (nothing takes it)"));
        let Some(f) = self.flows.remove(&number) else {
            return;
        };
        // (Its socket closed with the engine's lock let go.)
        let gone = self.sub.engine.rx.lock_ok().remove(&number);
        drop(gone);
        if let Kind::Unicast {
            flowctl,
            handle: Some(h),
        } = f.kind
        {
            *self.seq = self.seq.wrapping_add(1);
            let _ = ask(
                self.sub.ip,
                flowctl,
                &flowctl::stop_request(*self.seq, h),
                flowctl::op::STOP,
            );
        }
    }

    /// A unicast flow `number` asked of the transmitter at `flowctl`; on its yes, received;
    /// otherwise its channels failed with the answer's code (0: none) and held back.
    #[allow(clippy::too_many_arguments)]
    fn setup(
        &mut self,
        number: u16,
        device: &str,
        flowctl: SocketAddr,
        slots: &[u16],
        bits: u16,
        fpp: u16,
        latency_ns: u32,
    ) {
        let ip = self.sub.ip;
        let Ok(sock) = rx_socket(ip) else {
            return;
        };
        let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
        *self.seq = self.seq.wrapping_add(1);
        let req = flowctl::setup_request(
            *self.seq,
            &Setup {
                device: self.me.to_owned(),
                flow_name: flowctl::flow_name(usize::from(number), self.dev.identity.process_id),
                rate: self.dev.format.rate,
                bits: u32::from(bits),
                channels: slots.to_vec(),
                fpp,
                port,
                ip,
            },
        );
        let rxs = rxs_in(&self.plan.slots, number);
        let began = Instant::now();
        let answer = ask(ip, flowctl, &req, flowctl::op::SETUP);
        log(&format!(
            "flow {number} from {device} ({} channel(s), port {port}): {} in {} ms",
            slots.len(),
            match &answer {
                Some((1, _)) => "set up".to_owned(),
                Some((code, _)) => format!("refused ({code:#06x})"),
                None => "no answer".to_owned(),
            },
            began.elapsed().as_millis()
        ));
        match answer {
            Some((1, body)) if body.len() >= 6 => {
                let handle: flowctl::Handle = body[..6].try_into().unwrap_or_default();
                let latency = frames(latency_ns, self.dev.format.rate);
                let (map, _) = flow_slots(&self.plan.slots, number, slots.len());
                // Only the transmitter's packets.
                let mut run = RxRun::new(sock, map, usize::from(bits / 8), latency, false);
                run.source = Some(flowctl.ip());
                self.sub.engine.rx.lock_ok().insert(number, run);
                self.flows.insert(
                    number,
                    Flow {
                        number,
                        device: device.to_owned(),
                        kind: Kind::Unicast {
                            flowctl,
                            handle: Some(handle),
                        },
                        slots: slots.to_vec(),
                        bits,
                        fpp,
                        latency_ns,
                        created: self.now,
                        last_packet: None,
                    },
                );
                for rx in rxs {
                    self.failed.remove(&rx);
                }
            }
            other => {
                let code = other.map_or(0, |(r, _)| r);
                for rx in &rxs {
                    self.failed.insert(*rx, code);
                }
                // The failed set-up's own channels wait to be tried again, not the
                // device's others (those in a working flow lost their info,
                // and the flow was stopped).
                self.hold(&rxs);
            }
        }
    }

    /// Multicast flow `bundle` of `device` joined as our flow `number`, sized as its own
    /// TXT says.
    fn join(&mut self, number: u16, device: &str, bundle: u16) {
        let ip = self.sub.ip;
        let rate = self.dev.format.rate;
        // A join that can't be made: its channels wait before the next try (
        // 600 ms and a log line every pass).
        let rxs = rxs_in(&self.plan.slots, number);
        let Some((b, transmitter)) = mdns::resolve(
            ip,
            &format!("{bundle}@{device}"),
            "_netaudio-bund",
            Duration::from_millis(600),
        )
        .and_then(|r| Some((BundleInfo::from_txt(&r.txt)?, r.addr.ip()))) else {
            log(&format!(
                "flow {number}: multicast flow {bundle}@{device} not found"
            ));
            self.hold(&rxs);
            return;
        };
        // The flow at another rate (its own TXT says, where the channel's didn't): not
        // joined, "formats don't match".
        if b.rate.is_some_and(|r| r != rate) {
            for rx in &rxs {
                self.failed.insert(*rx, receiver::FORMAT_MULTICAST);
            }
            self.hold(&rxs);
            return;
        }
        log(&format!(
            "flow {number}: joining multicast flow {bundle}@{device} at {}:{}",
            b.group, b.port
        ));
        let Ok(sock) = group_socket(ip, b.group, b.port) else {
            self.hold(&rxs);
            return;
        };
        // What it plays at, as a set-up flow's (the transmitter's shown).
        let latency_ns = flowctl::flow_latency_ns(b.latency_ns, self.dev.active_latency_ns);
        let latency = frames(latency_ns, rate);
        // Sized as the flow's own TXT says (the channel's `nchan` is min(8,
        // its device's channels), a 2-channel flow of a 64-channel device was read as 8
        // channels, garbled); a position past it fails.
        let (map, past) = flow_slots(&self.plan.slots, number, b.nchan);
        for rx in map.iter().flatten() {
            if self.failed.get(rx) == Some(&receiver::BUNDLE_POSITION) {
                self.failed.remove(rx);
            }
        }
        for rx in &past {
            self.failed.insert(*rx, receiver::BUNDLE_POSITION);
        }
        // Looked up again after the wait (its TXT may be stale; failed for
        // good).
        self.hold(&past);
        // Only the transmitter's packets, as a unicast flow's: any host
        // sending to the group and port was played.
        let mut run = RxRun::new(sock, map, usize::from(b.bits / 8), latency, true);
        run.source = Some(transmitter);
        self.sub.engine.rx.lock_ok().insert(number, run);
        self.flows.insert(
            number,
            Flow {
                number,
                device: device.to_owned(),
                kind: Kind::Multicast {
                    group: b.group,
                    port: b.port,
                    bundle,
                },
                slots: vec![0; b.nchan],
                bits: b.bits,
                fpp: b.fpp,
                latency_ns,
                created: self.now,
                last_packet: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer from another address than the one asked is passed over, though its number
    /// fits. (Linux: every 127.x address is there.)
    #[cfg(target_os = "linux")]
    #[test]
    fn an_answer_counts_only_from_the_address_asked() {
        let bind = |last| UdpSocket::bind((Ipv4Addr::new(127, 0, 0, last), 0)).unwrap();
        let (asked, other) = (bind(1), bind(2));
        let to = asked.local_addr().unwrap();
        let answering = std::thread::spawn(move || {
            let mut b = [0u8; 64];
            let (n, from) = asked.recv_from(&mut b).unwrap();
            assert_eq!(n, 10);
            // The request again with its result set: refused by the other, then taken.
            b[9] = 0x30;
            other.send_to(&b[..n], from).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            b[9] = 1;
            asked.send_to(&b[..n], from).unwrap();
        });
        let req = [0x12, 0, 0, 10, 0, 7, 1, 0, 0, 0];
        assert_eq!(
            ask(Ipv4Addr::LOCALHOST, to, &req, 0x0100),
            Some((1, Vec::new()))
        );
        answering.join().unwrap();
    }

    #[test]
    fn retry_after_backs_off_to_the_resolve_period() {
        assert_eq!(retry_after(0), Duration::from_secs(1));
        assert_eq!(retry_after(1), Duration::from_secs(1));
        assert_eq!(retry_after(2), Duration::from_secs(2));
        assert_eq!(retry_after(3), Duration::from_secs(4));
        assert_eq!(retry_after(4), RESOLVE_EVERY);
        assert_eq!(retry_after(40), RESOLVE_EVERY);
    }

    fn info(rate: u32) -> ChanInfo {
        ChanInfo {
            flowctl: SocketAddr::from((Ipv4Addr::LOCALHOST, 4455)),
            id: 1,
            nchan: 8,
            bits: 24,
            fpp_max: 64,
            latency_ns: 1_000_000,
            bundle: None,
            rate: Some(rate),
        }
    }

    #[test]
    fn misses_wait_longer_each_time_and_hurry_the_next_pass_at_first() {
        let mut r = Receiving::new();
        assert_eq!(r.next_pass(), Duration::from_secs(2));
        let then = Instant::now();
        let keys = vec![(1, "tx".to_owned(), "01".to_owned())];
        let lookup = vec![("01@tx".to_owned(), "_netaudio-chan".to_owned())];
        let key = ("tx".to_owned(), "01".to_owned());
        assert_eq!(r.to_look_up(&keys, then), lookup);
        r.looked_up(key.clone(), None, then);
        assert_eq!(r.next_pass(), Duration::from_secs(1));
        assert!(r.to_look_up(&keys, then).is_empty());
        let later = then + Duration::from_secs(1);
        assert_eq!(r.to_look_up(&keys, later), lookup);
        for _ in 0..3 {
            r.looked_up(key.clone(), None, later);
        }
        assert_eq!(r.next_pass(), Duration::from_secs(2));
        // Found: kept, however long ago.
        r.looked_up(key, Some(info(48_000)), later);
        assert!(
            r.to_look_up(&keys, later + Duration::from_secs(60))
                .is_empty()
        );
    }

    #[test]
    fn a_source_at_another_rate_fails_until_a_lookup_says_they_agree() {
        let mut r = Receiving::new();
        let then = Instant::now();
        let key = ("tx".to_owned(), "01".to_owned());
        r.looked_up(key.clone(), Some(info(96_000)), then);
        assert_eq!(r.info_for(1, &key, 48_000, then), None);
        assert_eq!(r.failed.get(&1), Some(&receiver::FORMAT_UNICAST));
        // Its lookup waits: still said.
        let later = then + Duration::from_secs(1);
        assert_eq!(r.info_for(1, &key, 48_000, later), None);
        assert_eq!(r.failed.get(&1), Some(&receiver::FORMAT_UNICAST));
        r.looked_up(key.clone(), Some(info(48_000)), later);
        assert_eq!(r.info_for(1, &key, 48_000, later), Some(info(48_000)));
        assert_eq!(r.failed.get(&1), None);
    }

    /// One flow of a device lost: its own channels are looked up again, the others' lookups
    /// and places stay.
    #[test]
    fn a_lost_flow_forgets_its_own_channels_only() {
        let now = Instant::now();
        let flow = |kind: Kind, slots: Vec<u16>| Flow {
            number: 1,
            device: "tx".into(),
            kind,
            slots,
            bits: 24,
            fpp: 32,
            latency_ns: 0,
            created: now,
            last_packet: None,
        };
        let unicast = flow(
            Kind::Unicast {
                flowctl: SocketAddr::from((Ipv4Addr::LOCALHOST, 4455)),
                handle: None,
            },
            vec![1, 2],
        );
        let multicast = flow(
            Kind::Multicast {
                group: Ipv4Addr::new(239, 255, 1, 2),
                port: 4321,
                bundle: 3,
            },
            vec![0; 2],
        );
        let one = info(48_000);
        let other = ChanInfo {
            id: 9,
            ..one.clone()
        };
        let joined = ChanInfo {
            bundle: Some((3, 1)),
            ..other.clone()
        };
        assert!(in_flow(Some(&one), &unicast));
        assert!(!in_flow(Some(&other), &unicast));
        assert!(!in_flow(None, &unicast));
        assert!(in_flow(Some(&joined), &multicast));
        assert!(!in_flow(Some(&one), &multicast));
    }

    #[test]
    fn hold_lookup_waits_the_longest_and_keeps_more_misses() {
        let then = Instant::now();
        let now = then + Duration::from_secs(5);
        let a = ("tx".to_owned(), "01".to_owned());
        let b = ("tx".to_owned(), "02".to_owned());
        let mut resolved: Resolved = BTreeMap::new();
        resolved.insert(a.clone(), (then, None, 1));
        resolved.insert(b.clone(), (then, None, 7));
        hold_lookup(&mut resolved, &a, now);
        hold_lookup(&mut resolved, &b, now);
        // Not looked up: nothing added.
        hold_lookup(&mut resolved, &("tx".to_owned(), "03".to_owned()), now);
        assert_eq!(resolved[&a], (now, None, 4));
        assert_eq!(resolved[&b], (now, None, 7));
        assert_eq!(resolved.len(), 2);
    }

    #[test]
    fn rxs_in_lists_a_flows_channels_in_order() {
        let slots: PlanSlots = [(3, (1, 0)), (1, (2, 0)), (2, (1, 1)), (5, (1, 0))].into();
        assert_eq!(rxs_in(&slots, 1), vec![2, 3, 5]);
        assert_eq!(rxs_in(&slots, 2), vec![1]);
        assert!(rxs_in(&slots, 9).is_empty());
    }

    #[test]
    fn flow_slots_places_shared_slots_and_sets_aside_those_past_the_end() {
        // Channels 1 and 4 share slot 0 (§7.3); channel 6 is past a 2-slot flow; channel 2
        // is in another flow.
        let slots: PlanSlots = [
            (1, (7, 0)),
            (2, (8, 0)),
            (3, (7, 1)),
            (4, (7, 0)),
            (6, (7, 2)),
        ]
        .into();
        let (map, past) = flow_slots(&slots, 7, 2);
        assert_eq!(map, vec![vec![1, 4], vec![3]]);
        assert_eq!(past, vec![6]);
        let (map, past) = flow_slots(&slots, 7, 4);
        assert_eq!(map, vec![vec![1, 4], vec![3], vec![6], vec![]]);
        assert!(past.is_empty());
        let (map, past) = flow_slots(&slots, 9, 1);
        assert_eq!(map, vec![Vec::<usize>::new()]);
        assert!(past.is_empty());
    }

    #[test]
    fn frames_at_the_rate() {
        assert_eq!(frames(1_000_000, 48_000), 48);
        assert_eq!(frames(40_000_000, 96_000), 3840);
        assert_eq!(frames(1_000_000, 44_100), 44);
        assert_eq!(frames(u32::MAX, 96_000), 412_316);
    }
}
