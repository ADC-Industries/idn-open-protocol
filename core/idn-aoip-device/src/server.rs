//! The device on the network: a socket on each of its ports (§1.3) answering through
//! [`crate::arc`], [`crate::settings`] and [`crate::flowctl`], the heartbeat every second
//! (§4.8), notifications after changes (§4.7), and its mDNS ([`crate::mdns`]).
//!
//! What the controller changes comes out as [`Event`]s for the program (saving names
//! and subscriptions, starting and stopping flows' audio, subscribing).

use crate::arc::{self, Change};
use crate::device::{self, Device};
use crate::flowctl::FlowEvent;
use crate::mdns::{self, Ports, Responder};
use crate::settings::{self, Asked, Seq};
use idn_common::net::recv_or_wait;
use idn_common::sync::LockOk as _;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What happened, for the program around the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A controller changed something (names, subscriptions, latency, multicast flows).
    Changed(Change),
    /// A receiver's flow-control request started, changed or stopped a unicast flow.
    Flow(FlowEvent),
}

/// What the heartbeat says that the device itself can't know (its clock, levels and
/// receive latency), filled by the program each second.
pub type BeatSource = Arc<dyn Fn() -> settings::Beat + Send + Sync>;

/// The clock status a settings request is answered with (§4.6): `None` while the clock
/// isn't running or its leader isn't known.
pub type ClockSource = Arc<dyn Fn() -> Option<(bool, i32, [u8; 8])> + Send + Sync>;

/// The running device. Dropping it stops its threads and says goodbye on mDNS.
pub struct Server {
    pub device: Arc<Mutex<Device>>,
    stop: Arc<AtomicBool>,
    mdns: Arc<Mutex<Option<Responder>>>,
    ports: Ports,
    notify: Arc<UdpSocket>,
    seq: Arc<Mutex<Seq>>,
    /// Its threads: a dead one is said ([`Server::dead`]), all waited for at shutdown so
    /// its ports are free when it returns.
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

fn bind(ip: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    // Windows lets a socket on one address take a port another program holds on every
    // address (it would take that program's requests): so the port is tried on every
    // address first, and taken there by someone is "in use" as on Linux.
    #[cfg(windows)]
    if let Err(e) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))
        && e.kind() == io::ErrorKind::AddrInUse
    {
        return Err(in_use(port, e));
    }
    // Every address only when this one isn't the machine's (on Windows the
    // fallback after "in use" took the port beside the program holding it, and no request
    // came).
    let s = UdpSocket::bind((ip, port))
        .or_else(|e| {
            if e.kind() == io::ErrorKind::AddrNotAvailable {
                UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))
            } else {
                Err(e)
            }
        })
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AddrInUse {
                in_use(port, e)
            } else {
                io::Error::new(e.kind(), format!("port {port}: {e}"))
            }
        })?;
    s.set_read_timeout(Some(Duration::from_millis(250)))?;
    Ok(s)
}

/// A device's port taken: most often another device program on the same computer.
fn in_use(port: u16, e: io::Error) -> io::Error {
    io::Error::new(
        e.kind(),
        format!(
            "port {port} is in use: another program on this computer is already a device on \
             that network (Dante Virtual Soundcard, Dante Via, or idn-aoip running already); \
             one per computer, or give this one other ports (--ports)"
        ),
    )
}

/// A socket for sending to the notification and heartbeat groups on `ip`'s interface.
fn sender(ip: Ipv4Addr) -> io::Result<UdpSocket> {
    let s = UdpSocket::bind((ip, 0))?;
    s.set_multicast_ttl_v4(1)?;
    // Out through `ip`'s card (Windows takes the default route's otherwise).
    if !ip.is_unspecified() {
        let _ = socket2::SockRef::from(&s).set_multicast_if_v4(&ip);
    }
    Ok(s)
}

impl Server {
    /// Starts `device` on its interface address with `ports`, sending events to
    /// `events`; `beat` and `clock` say what the heartbeat and the clock status carry.
    pub fn start(
        device: Device,
        ports: Ports,
        events: Sender<Event>,
        beat: BeatSource,
        clock: ClockSource,
        version: (u8, u8, u16),
    ) -> io::Result<Server> {
        let ip = device.identity.ip;
        let arc_s = bind(ip, ports.arc)?;
        let cmc_s = bind(ip, ports.cmc)?;
        let flow_s = bind(ip, ports.flow)?;
        let set_s = bind(ip, ports.settings)?;
        let notify = Arc::new(sender(ip)?);
        let device = Arc::new(Mutex::new(device));
        let stop = Arc::new(AtomicBool::new(false));
        let seq = Arc::new(Mutex::new(Seq::default()));
        let host = mdns::host_label(&device.lock_ok().identity.name);
        let svc = mdns::services(&device.lock_ok(), ports, &[]);
        let responder = Responder::start(ip, host, svc)
            .map_err(|e| io::Error::new(e.kind(), format!("mDNS: {e}")))?;
        let mdns_r = Arc::new(Mutex::new(Some(responder)));
        let s = Server {
            device: device.clone(),
            stop: stop.clone(),
            mdns: mdns_r.clone(),
            ports,
            notify: notify.clone(),
            seq: seq.clone(),
            threads: Mutex::new(Vec::new()),
        };

        // ARC (§3).
        {
            let (dev, st, ev, n, sq, md) = (
                device.clone(),
                stop.clone(),
                events.clone(),
                notify.clone(),
                seq.clone(),
                mdns_r.clone(),
            );
            s.keep(spawn("idn-aoip-arc", move || {
                serve_arc(arc_s, dev, st, ev, n, sq, md, ip, ports)
            })?);
        }

        // Flow control (§6).
        {
            let (dev, st, ev) = (device.clone(), stop.clone(), events.clone());
            s.keep(spawn("idn-aoip-flowctl", move || {
                serve_flowctl(flow_s, dev, st, ev)
            })?);
        }

        // Settings requests (§4.2): answered to the group and to the asker.
        {
            let (dev, st, n, sq, clk) = (
                device.clone(),
                stop.clone(),
                notify.clone(),
                seq.clone(),
                clock.clone(),
            );
            s.keep(spawn("idn-aoip-settings", move || {
                serve_settings(set_s, dev, st, n, sq, clk, version)
            })?);
        }

        // The sample-rate and encoding status, said once at the start (as netaudio's own
        // device does, §4.10): a controller has the current values before it asks.
        {
            let d = device.lock_ok().clone();
            say_once(
                &notify,
                &seq,
                &d,
                [
                    (settings::kind::SAMPLE_RATE, settings::sample_rate(&d)),
                    (settings::kind::ENCODING, settings::encoding(&d)),
                ],
            );
        }

        // CMC registration (§4.9).
        {
            let (dev, st) = (device.clone(), stop.clone());
            let settings_port = ports.settings;
            s.keep(spawn("idn-aoip-cmc", move || {
                serve_cmc(cmc_s, dev, st, settings_port)
            })?);
        }

        // At start: board and product info, once (§4.2); then the heartbeat each second.
        {
            let d = device.lock_ok().clone();
            say_once(
                &notify,
                &seq,
                &d,
                [
                    (settings::kind::BOARD, settings::board(&d, version)),
                    (settings::kind::PRODUCT, settings::product(&d, version)),
                ],
            );
        }
        {
            let (dev, st, n, sq) = (device.clone(), stop.clone(), notify.clone(), seq.clone());
            s.keep(spawn("idn-aoip-heartbeat", move || {
                heartbeat(dev, st, n, sq, beat)
            })?);
        }
        Ok(s)
    }

    /// Sends the channel-change notification for receive channels `changed` (a status
    /// moved, §6.7: the program's receiver calls this).
    pub fn channels_changed(&self, changed: &[usize]) {
        let d = self.device.lock_ok().clone();
        let content = settings::channels_changed(changed);
        let m = settings::message(
            &d,
            settings::SETTINGS,
            self.seq.lock_ok().bump(),
            settings::kind::CHANNELS_CHANGED,
            &content,
        );
        let _ = self.notify.send_to(
            &m,
            SocketAddrV4::new(settings::NOTIFY.0, settings::NOTIFY.1),
        );
    }

    /// The device's services again (after the program changed names or flows itself).
    pub fn announce(&self) {
        // The responder held first, then the device read.
        let held = self.mdns.lock_ok();
        if let Some(r) = held.as_ref() {
            let d = self.device.lock_ok().clone();
            r.set(
                mdns::services(&d, self.ports, &bundles(&d)),
                mdns::host_label(&d.identity.name),
            );
        }
    }

    /// The responses its mDNS responder hears, for the network's device list in the same
    /// program (one socket on 5353 per process).
    pub fn mdns_heard(&self) -> Option<mdns::Heard> {
        self.mdns.lock_ok().as_ref().map(|r| r.tap())
    }

    /// Holds a multicast group for this device's flow (§2.6), or lets it go.
    pub fn reserve(&self, group: Ipv4Addr) {
        if let Some(r) = self.mdns.lock_ok().as_ref() {
            r.reserve(group);
        }
    }

    pub fn release(&self, group: Ipv4Addr) {
        if let Some(r) = self.mdns.lock_ok().as_ref() {
            r.release(group);
        }
    }

    /// Where a datagram from this device's flow sockets goes for a multicast flow.
    pub fn multicast_to(group: Ipv4Addr, port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(group, port))
    }
}

/// This machine's addresses, listed again when the list is 5 s old (not at each request
/// refused).
#[derive(Default)]
struct OwnAddresses(std::cell::RefCell<Option<(Instant, Vec<Ipv4Addr>)>>);

impl OwnAddresses {
    fn has(&self, a: IpAddr) -> bool {
        let mut listed = self.0.borrow_mut();
        if listed
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(5))
        {
            let now = idn_open_protocol::discovery::ifaces::ipv4_multicast_interfaces();
            *listed = Some((Instant::now(), now.iter().map(|i| i.addr).collect()));
        }
        listed
            .as_ref()
            .is_some_and(|(_, l)| l.iter().any(|x| a == *x))
    }
}

/// The ARC thread (§3): requests answered, renames to a name another device has refused,
/// and what changed passed on, notified and announced.
#[allow(clippy::too_many_arguments)]
fn serve_arc(
    arc_s: UdpSocket,
    dev: Arc<Mutex<Device>>,
    st: Arc<AtomicBool>,
    ev: Sender<Event>,
    n: Arc<UdpSocket>,
    sq: Arc<Mutex<Seq>>,
    md: Arc<Mutex<Option<Responder>>>,
    ip: Ipv4Addr,
    ports: Ports,
) {
    let mut buf = vec![0u8; 2048];
    let mut last_check: Option<Instant> = None;
    let mut refused = idn_open_protocol::log::Throttle::new(Duration::from_secs(10));
    let own = OwnAddresses::default();
    while !st.load(Ordering::Relaxed) {
        let Some((len, from)) = recv_or_wait(&arc_s, &mut buf) else {
            continue;
        };
        // (The interfaces are looked at with the device let go.)
        let may = || {
            let writers = dev.lock_ok().writers.clone();
            writers.may(from.ip(), |a| a == ip || own.has(a))
        };
        if arc::is_write(&buf[..len]) && !may() {
            if let Some(r) = arc::refusal(&buf[..len]) {
                let _ = arc_s.send_to(&r, from);
            }
            refused.log(
                &format!(
                    "audio device: a change from {} refused (its writers are set)",
                    from.ip()
                ),
                "refused",
            );
            continue;
        }
        if name_taken(&buf[..len], &dev, &mut last_check, ip, ports) {
            if let Some(r) = arc::refusal(&buf[..len]) {
                let _ = arc_s.send_to(&r, from);
            }
            continue;
        }
        let a = arc::answer(&mut dev.lock_ok(), &buf[..len]);
        if let Some(r) = a.reply {
            let _ = arc_s.send_to(&r, from);
        }
        if a.changes.is_empty() {
            continue;
        }
        arc_changed(a.changes, &dev, &ev, &n, &sq, &md, ports);
    }
}

/// Whether an ARC request renames the device to a name another device on the network has:
/// refused, not taken (both answered for it, and the other device renamed
/// itself; every subscription to it broke). Its own answer is from this address.
/// (A valid name only, and one check a second at most: a bug run, each
/// cost this thread 600 ms and a stream of renames held every
/// controller's requests. Past that, refused. A reset to the start name
/// is checked too.)
fn name_taken(
    req: &[u8],
    dev: &Mutex<Device>,
    last_check: &mut Option<Instant>,
    ip: Ipv4Addr,
    ports: Ports,
) -> bool {
    let asked = arc::rename_device_to(req)
        .or_else(|| arc::is_rename_reset(req).then(|| dev.lock_ok().identity.default_name.clone()));
    if let Some(name) = asked
        && device::device_name_ok(&name)
        && !dev.lock_ok().identity.name.eq_ignore_ascii_case(&name)
        && (last_check.is_some_and(|t: Instant| t.elapsed() < Duration::from_secs(1)) || {
            *last_check = Some(Instant::now());
            mdns::resolve(ip, &name, "_netaudio-arc", Duration::from_millis(600))
                .is_some_and(|r| r.addr != SocketAddr::from((ip, ports.arc)))
        })
    {
        return true;
    }
    false
}

/// Who hears of `changes`: the notification group (§4.7), with the receive channels its
/// mask names; and whether the device's services are announced again.
fn told(changes: &[Change]) -> (Option<Vec<usize>>, bool) {
    let mut notify: Option<Vec<usize>> = None;
    let mut announce = false;
    for c in changes {
        match c {
            Change::RxName(ch) | Change::Subscription(ch) => {
                notify.get_or_insert_default().push(*ch);
            }
            // §4.7: after a TX rename too (controllers read the lists again
            // on it). The mask names RX channels: none here.
            Change::TxName(_) => {
                notify.get_or_insert_default();
                announce = true;
            }
            Change::DeviceName(_) | Change::FlowDeleted(_) => announce = true,
            // Announced by the program once its group is checked and held
            // (§2.6; it was advertised before).
            Change::FlowCreated(_) | Change::Latency(_) => {}
        }
    }
    (notify, announce)
}

/// What an ARC request changed: passed on to the program, the channel-change
/// notification sent (§4.7), and the device's services announced again.
fn arc_changed(
    changes: Vec<Change>,
    dev: &Mutex<Device>,
    ev: &Sender<Event>,
    n: &UdpSocket,
    sq: &Mutex<Seq>,
    md: &Mutex<Option<Responder>>,
    ports: Ports,
) {
    let d = dev.lock_ok().clone();
    let (notify, announce) = told(&changes);
    for c in changes {
        let _ = ev.send(Event::Changed(c));
    }
    if let Some(rx) = notify {
        let content = settings::channels_changed(&rx);
        let m = settings::message(
            &d,
            settings::SETTINGS,
            sq.lock_ok().bump(),
            settings::kind::CHANNELS_CHANGED,
            &content,
        );
        let _ = n.send_to(
            &m,
            SocketAddrV4::new(settings::NOTIFY.0, settings::NOTIFY.1),
        );
    }
    if announce {
        // The device as it is once the responder is held (mdns, then the
        // device): an older copy set after a newer one advertised the old
        // name.
        let held = md.lock_ok();
        if let Some(r) = held.as_ref() {
            let d = dev.lock_ok().clone();
            r.set(
                mdns::services(&d, ports, &bundles(&d)),
                mdns::host_label(&d.identity.name),
            );
        }
    }
}

/// The flow-control thread (§6): receivers' requests answered, and the unicast flows
/// they start, change or stop passed on.
fn serve_flowctl(
    flow_s: UdpSocket,
    dev: Arc<Mutex<Device>>,
    st: Arc<AtomicBool>,
    ev: Sender<Event>,
) {
    let mut buf = vec![0u8; 2048];
    while !st.load(Ordering::Relaxed) {
        let Some((len, from)) = recv_or_wait(&flow_s, &mut buf) else {
            continue;
        };
        let (reply, event) = {
            let mut d = dev.lock_ok();
            let (count, rate) = (d.tx.len(), d.format.rate);
            let ip = match from.ip() {
                std::net::IpAddr::V4(a) => Some(a),
                std::net::IpAddr::V6(_) => None,
            };
            d.tx_flows.answer_from(&buf[..len], ip, count, rate)
        };
        if let Some(r) = reply {
            let _ = flow_s.send_to(&r, from);
        }
        if let Some(e) = event {
            let _ = ev.send(Event::Flow(e));
        }
    }
}

/// The settings thread (§4.2): each request answered to the group and to the asker.
fn serve_settings(
    set_s: UdpSocket,
    dev: Arc<Mutex<Device>>,
    st: Arc<AtomicBool>,
    n: Arc<UdpSocket>,
    sq: Arc<Mutex<Seq>>,
    clk: ClockSource,
    version: (u8, u8, u16),
) {
    let mut buf = vec![0u8; 2048];
    let mut said: std::collections::HashMap<[u8; 8], Instant> = Default::default();
    while !st.load(Ordering::Relaxed) {
        let Some((len, from)) = recv_or_wait(&set_s, &mut buf) else {
            continue;
        };
        let Some(asked) = settings::asked(&buf[..len]) else {
            continue;
        };
        let d = dev.lock_ok().clone();
        let Some((kind, content)) = settings_reply(asked, &d, &clk, version) else {
            continue;
        };
        let m = settings::message(&d, settings::SETTINGS, sq.lock_ok().bump(), kind, &content);
        // To the group at most once a kind every 250 ms (each
        // request of a stranger's flood was multicast); the asker always.
        let now = Instant::now();
        let to_group = said
            .get(&kind)
            .is_none_or(|t: &Instant| now.duration_since(*t) >= Duration::from_millis(250));
        if to_group {
            said.insert(kind, now);
            let _ = n.send_to(
                &m,
                SocketAddrV4::new(settings::NOTIFY.0, settings::NOTIFY.1),
            );
        }
        // To the asker too for these, and for the others when the group's was
        // held back (a second controller got nothing).
        if !to_group
            || matches!(
                asked,
                Asked::Board | Asked::Product | Asked::SampleRate | Asked::Encoding
            )
        {
            let _ = set_s.send_to(&m, from);
        }
    }
}

/// The kind and content of the answer to a settings request; `None` for none.
fn settings_reply(
    asked: Asked,
    d: &Device,
    clk: &ClockSource,
    version: (u8, u8, u16),
) -> Option<([u8; 8], Vec<u8>)> {
    Some(match asked {
        Asked::Board => (settings::kind::BOARD, settings::board(d, version)),
        Asked::Product => (settings::kind::PRODUCT, settings::product(d, version)),
        Asked::Network => (settings::kind::NETWORK, settings::network(d)),
        Asked::ClearConfig => (settings::kind::CLEAR_CONFIG, settings::clear_config()),
        Asked::SampleRate => (settings::kind::SAMPLE_RATE, settings::sample_rate(d)),
        Asked::Encoding => (settings::kind::ENCODING, settings::encoding(d)),
        Asked::Clock => match clk() {
            Some((locked, ppb, leader)) => (
                settings::kind::CLOCK,
                settings::clock(d, locked, ppb, leader),
            ),
            // No clock or no known leader: no reply (§4.6).
            None => return None,
        },
    })
}

/// Settings said once to the notification group, unasked.
fn say_once(notify: &UdpSocket, seq: &Mutex<Seq>, d: &Device, said: [([u8; 8], Vec<u8>); 2]) {
    for (kind, content) in said {
        let m = settings::message(d, settings::SETTINGS, seq.lock_ok().bump(), kind, &content);
        let _ = notify.send_to(
            &m,
            SocketAddrV4::new(settings::NOTIFY.0, settings::NOTIFY.1),
        );
    }
}

/// The CMC thread (§4.9): registrations answered with the settings port.
fn serve_cmc(cmc_s: UdpSocket, dev: Arc<Mutex<Device>>, st: Arc<AtomicBool>, settings_port: u16) {
    let mut buf = vec![0u8; 2048];
    while !st.load(Ordering::Relaxed) {
        let Some((len, from)) = recv_or_wait(&cmc_s, &mut buf) else {
            continue;
        };
        let req = &buf[..len];
        if !settings::is_cmc_registration(req) {
            continue;
        }
        let Some(h) = arc::request_header(req) else {
            continue;
        };
        let body = settings::cmc_registration(&dev.lock_ok(), settings_port);
        let _ = cmc_s.send_to(&arc::reply(h, arc::OK, &body), from);
    }
}

/// The heartbeat thread (§4.8): one each second to the heartbeat group.
fn heartbeat(
    dev: Arc<Mutex<Device>>,
    st: Arc<AtomicBool>,
    n: Arc<UdpSocket>,
    sq: Arc<Mutex<Seq>>,
    beat: BeatSource,
) {
    let mut next = Instant::now();
    while !st.load(Ordering::Relaxed) {
        next += Duration::from_secs(1);
        if let Some(w) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(w);
        } else if Instant::now().duration_since(next) > Duration::from_secs(1) {
            // A stall (a paused machine, sleep): on from now, not the missed
            // ones back to back.
            next = Instant::now();
        }
        let d = dev.lock_ok().clone();
        let s = sq.lock_ok().bump();
        let content = settings::heartbeat(s, &beat());
        let m = settings::message(&d, settings::BEAT, s, settings::kind::HEARTBEAT, &content);
        let _ = n.send_to(
            &m,
            SocketAddrV4::new(settings::HEARTBEAT.0, settings::HEARTBEAT.1),
        );
    }
}

impl Server {
    /// Stops answering and says goodbye on mDNS (the responder's drop): at a stop, while
    /// other parts of the program may still hold the server.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.mdns.lock_ok().take();
        // Each wakes within its read timeout (the heartbeat's second at most).
        let me = std::thread::current().id();
        // (Taken out first: the lock is free while they are waited for.)
        let threads = std::mem::take(&mut *self.threads.lock_ok());
        for t in threads {
            if t.thread().id() != me {
                let _ = t.join();
            }
        }
    }

    /// A thread of its that ended while it runs (a panic): its name.
    pub fn dead(&self) -> Option<String> {
        if self.stop.load(Ordering::Relaxed) {
            return None;
        }
        self.threads
            .lock_ok()
            .iter()
            .find(|t| t.is_finished())
            .map(|t| t.thread().name().unwrap_or("?").to_owned())
    }

    fn keep(&self, t: std::thread::JoinHandle<()>) {
        self.threads.lock_ok().push(t);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Each transmit channel's multicast flow and position (§2.4's `b.<flow>=<position>`).
fn bundles(d: &Device) -> Vec<(usize, u16, usize)> {
    let mut v = Vec::new();
    for (i, f) in d.tx_flows.flows.iter().enumerate() {
        if let Some(f) = f.as_ref().filter(|f| f.multicast && f.held) {
            for (pos, &ch) in f.channels.iter().enumerate() {
                if ch > 0 {
                    v.push((usize::from(ch), (i + 1) as u16, pos + 1));
                }
            }
        }
    }
    v
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Identity;
    use crate::receiver::{BundleInfo, ChanInfo};

    fn dev() -> Device {
        Device::new(
            Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
            2,
            8,
        )
    }

    /// Which changes the notification group hears of, and which are announced (§4.7, §2.4):
    /// a flow just made is neither until its group is held.
    #[test]
    fn who_is_told_of_a_change() {
        assert_eq!(told(&[]), (None, false));
        assert_eq!(told(&[Change::RxName(2)]), (Some(vec![2]), false));
        assert_eq!(
            told(&[Change::Subscription(1), Change::Subscription(9)]),
            (Some(vec![1, 9]), false)
        );
        assert_eq!(told(&[Change::TxName(3)]), (Some(vec![]), true));
        assert_eq!(told(&[Change::DeviceName(None)]), (None, true));
        assert_eq!(told(&[Change::FlowDeleted(1)]), (None, true));
        assert_eq!(told(&[Change::FlowCreated(1)]), (None, false));
        assert_eq!(told(&[Change::Latency(2_000_000)]), (None, false));
        assert_eq!(
            told(&[Change::TxName(1), Change::RxName(1)]),
            (Some(vec![1]), true)
        );
    }

    /// A device that is locked refuses changes, this machine's too, and keeps its state; it is
    /// read as before. One changed from some addresses only takes this machine's.
    #[test]
    fn a_change_is_taken_from_those_allowed_only() {
        use crate::arc::op;
        use crate::device::Writers;
        let ask = |writers: Writers, op: u16| {
            let mut d = dev();
            d.writers = writers;
            let before = d.clone();
            let dev = Arc::new(Mutex::new(d));
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let to = sock.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, events) = std::sync::mpsc::channel();
            let t = {
                let (dev, stop) = (dev.clone(), stop.clone());
                let n = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                std::thread::spawn(move || {
                    serve_arc(
                        sock,
                        dev,
                        stop,
                        tx,
                        n,
                        Default::default(),
                        Default::default(),
                        Ipv4Addr::LOCALHOST,
                        Ports::block(None),
                    )
                })
            };
            let me = UdpSocket::bind("127.0.0.1:0").unwrap();
            me.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req = Vec::new();
            for w in [0x27FFu16, 10, 1, op, 0] {
                req.extend_from_slice(&w.to_be_bytes());
            }
            me.send_to(&req, to).unwrap();
            let mut b = [0u8; 2048];
            let n = me.recv(&mut b).unwrap();
            stop.store(true, Ordering::Relaxed);
            t.join().unwrap();
            assert!(events.try_recv().is_err() || op == op::RENAME_DEVICE);
            let same = *dev.lock_ok() == before;
            (crate::u16_at(&b[..n], 8).unwrap(), same)
        };
        {
            let w = Writers::Nobody;
            for op in [
                op::RENAME_DEVICE,
                op::SET_LATENCY,
                op::TX_RENAME,
                op::TX_FLOW_CREATE,
                op::TX_FLOW_DELETE,
                op::RX_RENAME,
                op::SUBSCRIBE,
                op::UNSUBSCRIBE,
            ] {
                assert_eq!(ask(w.clone(), op), (arc::REFUSED, true), "{w:?} {op:#x}");
            }
            assert_eq!(ask(w, op::NAME).0, arc::OK);
        }
        // (A name reset, to the name it has.)
        let here = Writers::listed("192.0.2.1").unwrap();
        assert_eq!(ask(here, op::RENAME_DEVICE).0, arc::OK);
        assert_eq!(ask(Writers::Anyone, op::RENAME_DEVICE).0, arc::OK);
        assert!(Writers::listed("192.0.2.1, desk").is_err());
    }

    /// The message types a settings request is answered with (§4.2's table); no clock, no
    /// clock status.
    #[test]
    fn settings_requests_answered() {
        let clk: ClockSource = Arc::new(|| Some((true, 0, [1; 8])));
        let out: ClockSource = Arc::new(|| None);
        let d = dev();
        let kind = |a, clk: &ClockSource| settings_reply(a, &d, clk, (0, 4, 0)).map(|(k, _)| k);
        for (asked, low) in [
            (Asked::Board, 0x60),
            (Asked::Product, 0xC0),
            (Asked::Clock, 0x20),
            (Asked::Network, 0x11),
            (Asked::ClearConfig, 0x78),
        ] {
            assert_eq!(kind(asked, &clk), Some([0x07, 0x2A, 0, low, 0, 0, 0, 0]));
        }
        assert_eq!(kind(Asked::Clock, &out), None);
        assert!(kind(Asked::Network, &out).is_some());
    }

    /// A multicast flow from a controller's request to its services: made with the channels
    /// in the order asked for, announced only once its group is held, gone when deleted.
    /// The request byte by byte as idn-aoip-control.md §6.2.2 (configured: a name and a
    /// destination) and §6.2.4 (delete) lay them out; the reply as idn-aoip-device.md §3.10.
    #[test]
    fn a_multicast_flow_made_announced_and_deleted() {
        #[rustfmt::skip]
        let create = [
            0x27, 0x29, 0x00, 0x4C, 0x00, 0x01, 0x22, 0x01, 0x00, 0x00, // header, 76 bytes
            0x01, 0x01, 0x00, 0x10, 0x00, 0x00,
            0x00, 0x03,             // 16: flow 3
            0x00, 0x06,             // 18: persistent, with a destination
            0x00, 0x00, 0xBB, 0x80, // 20: 48000 Hz
            0x00, 0x00, 0x00, 0x18, // 24: 24 bits
            0x00, 0x01, 0x00, 0x02, // 28: one destination, two channels
            0x00, 0x44,             // 32: the destination at 68
            0x00, 0x05, 0x00, 0x02, // 34: channels 5 and 2
            0x00, 0x28,             // 38: the extension at 40
            0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 40
            0x00, 0x20,             // 48: 32 frames a packet
            0x00, 0x3C,             // 50: the label at 60
            0x00, 0x00, 0x00, 0x00, // 52
            0x00, 0x01,             // 56: native
            0x00, 0x00,             // 58
            b'S', b't', b'a', b'g', b'e', 0x00, 0x00, 0x00, // 60
            0x08, 0x02, 0x10, 0xE1, 239, 255, 1, 2, // 68: port 4321, 239.255.1.2
        ];
        let mut d = dev();
        let a = arc::answer(&mut d, &create);
        assert_eq!(
            a.reply.unwrap(),
            [
                0x27, 0x29, 0x00, 0x10, 0x00, 0x01, 0x22, 0x01, 0x00, 0x01, // OK
                0x00, 0x01, 0x00, 0x00, 0x00, 0x03, // one flow, number 3
            ]
        );
        assert_eq!(a.changes, [Change::FlowCreated(3)]);
        let flow = d.tx_flows.flows[2].clone().unwrap();
        assert_eq!(flow.channels, [5, 2]);
        assert_eq!(flow.to, (Ipv4Addr::new(239, 255, 1, 2), 4321));
        assert_eq!((flow.bytes, flow.fpp), (3, 32));
        assert_eq!(flow.name.as_deref(), Some("Stage"));

        // Its group not checked yet: nothing says it.
        let services = |d: &Device| mdns::services(d, Ports::block(None), &bundles(d));
        let bund = |s: &[mdns::Service]| {
            s.iter()
                .find(|s| s.kind == "_netaudio-bund")
                .map(|s| (s.instance.clone(), s.port, s.txt.clone()))
        };
        assert_eq!(bund(&services(&d)), None);
        assert!(bundles(&d).is_empty());

        d.tx_flows.flows[2].as_mut().unwrap().held = true;
        let s = services(&d);
        let (instance, port, txt) = bund(&s).unwrap();
        assert_eq!((instance.as_str(), port), ("3@Booth-IDN", 4455));
        for t in [
            "txtvers=1",
            "id=3",
            "nchan=2",
            "latency_ns=2000000",
            "rate=48000",
            "enc=24",
            "fpp=32",
            "a.0=239.255.1.2",
            "p.0=4321",
        ] {
            assert!(txt.contains(&t.to_owned()), "{t} in {txt:?}");
        }
        let b = BundleInfo::from_txt(&txt).unwrap();
        assert_eq!((b.group, b.port, b.nchan, b.fpp), (flow.to.0, 4321, 2, 32));
        // Its channels say their positions in it, the others nothing.
        let at = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 7), 4455));
        let channel = |name: &str| {
            let c = s.iter().find(|s| s.instance == name).unwrap();
            ChanInfo::from_txt(at, &c.txt).unwrap().bundle
        };
        assert_eq!(channel("TX 5@Booth-IDN"), Some((3, 1)));
        assert_eq!(channel("05@Booth-IDN"), Some((3, 1)));
        assert_eq!(channel("TX 2@Booth-IDN"), Some((3, 2)));
        assert_eq!(channel("TX 3@Booth-IDN"), None);

        // The number is taken now.
        let again = arc::answer(&mut d, &create);
        assert!(again.changes.is_empty());
        assert_ne!(crate::u16_at(&again.reply.unwrap(), 8), Some(1));

        let delete = [
            0x27, 0x29, 0x00, 0x10, 0x00, 0x02, 0x22, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x00, 0x03,
        ];
        let a = arc::answer(&mut d, &delete);
        assert_eq!(crate::u16_at(&a.reply.unwrap(), 8), Some(1));
        assert_eq!(a.changes, [Change::FlowDeleted(3)]);
        assert_eq!(bund(&services(&d)), None);
        assert!(bundles(&d).is_empty());
        // Deleted already: refused.
        assert!(arc::answer(&mut d, &delete).changes.is_empty());
    }

    /// A flow with a silent slot: the channels after it keep their positions, and no channel
    /// 0 is announced.
    #[test]
    fn a_silent_slot_keeps_the_positions() {
        let mut d = dev();
        let group = (Ipv4Addr::new(239, 255, 1, 2), 4321);
        d.tx_flows
            .create_multicast(2, None, vec![1, 0, 2], group, 3)
            .unwrap();
        d.tx_flows.flows[1].as_mut().unwrap().held = true;
        assert_eq!(bundles(&d), [(1, 2, 1), (2, 2, 3)]);
    }
}
