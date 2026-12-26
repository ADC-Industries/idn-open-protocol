//! Modbus TCP (idn-node.md §N.47, `modbus`): a client polling a device's points and sending them as
//! values on change (named `<device>/<point>`); writes only through the `modbus.write`
//! command, only to points the machine's own files mark `writable`, within their range.
//!
//! ```toml
//! [[modbus]]
//! name = "plc"
//! address = "192.168.1.50:502"
//! unit = 1
//! every_ms = 1000
//! [[modbus.points]]
//! name = "silo/3/level"
//! kind = "holding"          # holding | input | coil | discrete
//! address = 100
//! type = "u16"              # u16 i16 u32 i32 f32 (registers); coils are booleans
//! order = "big"             # 32-bit word order: big (high word first) or little
//! scale = 0.1               # value = raw × scale + offset
//! writable = false
//! min = 0                   # writes outside are refused
//! max = 1000
//! ```

use crate::link::modules::Outage;
use crate::refused::Code;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The settings (`[[modbus]]`).
pub use idn_link::config::{
    Device, Point, PointKind as Kind, PointType as Type, WordOrder as Order,
};

/// How many decimal places `x` (a scale or offset) needs, 0..=10: `0.1` → 1, `0.01` → 2,
/// `0.25` → 2, `1.0` → 0. Used to clean the f64 noise scaling leaves (`3 × 0.1` prints
/// `0.30000000000000004`), without inventing precision.
fn decimals(x: f64) -> u32 {
    let x = x.abs();
    if x == 0.0 || !x.is_finite() {
        return 0;
    }
    for d in 0..=10u32 {
        let f = 10f64.powi(d as i32);
        if ((x * f).round() / f - x).abs() <= x * 1e-12 {
            return d;
        }
    }
    10
}

/// Rounds `v` to `dp` decimal places through formatting, so a large magnitude keeps all
/// its integer digits (unlike multiply-and-round, which overflows f64's exact range).
fn round_dp(v: f64, dp: u32) -> f64 {
    if !v.is_finite() {
        return v;
    }
    format!("{v:.*}", dp as usize).parse().unwrap_or(v)
}

/// A point's registers: how many, and the value to them and back (the scale and offset
/// applied).
trait Codec {
    fn registers(&self) -> u16;
    fn decode(&self, regs: &[u16]) -> f64;
    fn encode(&self, v: f64) -> io::Result<Vec<u16>>;
}

impl Codec for Point {
    fn registers(&self) -> u16 {
        match self.ty {
            Type::U16 | Type::I16 => 1,
            _ => 2,
        }
    }

    /// Raw registers to the value.
    fn decode(&self, regs: &[u16]) -> f64 {
        let (hi, lo) = match (self.registers(), self.order) {
            (1, _) => (0, regs[0]),
            (_, Order::Big) => (regs[0], regs[1]),
            (_, Order::Little) => (regs[1], regs[0]),
        };
        let word = (hi as u32) << 16 | lo as u32;
        let raw = match self.ty {
            Type::U16 => lo as f64,
            Type::I16 => lo as i16 as f64,
            Type::U32 => word as f64,
            Type::I32 => word as i32 as f64,
            Type::F32 => f32::from_bits(word) as f64,
        };
        raw * self.scale.unwrap_or(1.0) + self.offset.unwrap_or(0.0)
    }

    /// A value to raw registers (the scale and offset undone, rounded for integers).
    fn encode(&self, v: f64) -> io::Result<Vec<u16>> {
        let raw = (v - self.offset.unwrap_or(0.0)) / self.scale.unwrap_or(1.0);
        let bad = || idn_common::err::invalid_input("the value doesn't fit the point's type");
        let word: u32 = match self.ty {
            Type::U16 if (0.0..=65535.0).contains(&raw.round()) => raw.round() as u32,
            Type::I16 if (-32768.0..=32767.0).contains(&raw.round()) => {
                raw.round() as i16 as u16 as u32
            }
            Type::U32 if (0.0..=u32::MAX as f64).contains(&raw.round()) => raw.round() as u32,
            Type::I32 if (i32::MIN as f64..=i32::MAX as f64).contains(&raw.round()) => {
                raw.round() as i32 as u32
            }
            Type::F32 if raw.is_finite() => (raw as f32).to_bits(),
            _ => return Err(bad()),
        };
        Ok(match (self.registers(), self.order) {
            (1, _) => vec![word as u16],
            (_, Order::Big) => vec![(word >> 16) as u16, word as u16],
            (_, Order::Little) => vec![word as u16, (word >> 16) as u16],
        })
    }
}

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_data(format_args!("modbus: {m}"))
}

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(3);

/// A connection to a device (tokio-modbus, Modbus TCP).
pub struct Client(tokio_modbus::client::Context);

/// What a request ended in: the connection failed (`Err`), or the device answered with
/// an exception for this point (`Ok(Err)`), or the data.
type Answer<T> = io::Result<Result<T, String>>;

async fn timed<T>(f: impl std::future::Future<Output = tokio_modbus::Result<T>>) -> Answer<T> {
    match tokio::time::timeout(TIMEOUT, f).await {
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "modbus: no answer")),
        Ok(Err(e)) => Err(bad(e)),
        Ok(Ok(Err(code))) => Ok(Err(format!("the device refused ({code})"))),
        Ok(Ok(Ok(v))) => Ok(Ok(v)),
    }
}

impl Client {
    pub async fn connect(address: &str, unit: u8) -> io::Result<Client> {
        let a = tokio::net::lookup_host(address)
            .await?
            .next()
            .ok_or_else(|| bad(format!("{address}: no address")))?;
        let c = tokio::time::timeout(
            TIMEOUT,
            tokio_modbus::client::tcp::connect_slave(a, tokio_modbus::Slave(unit)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{address}: no answer")))??;
        Ok(Client(c))
    }
}

/// The most registers, and the most bits, one request may read (Modbus' own limits).
const MOST_REGISTERS: u32 = 125;
const MOST_BITS: u32 = 2000;

/// Two points further apart than this many addresses that no point uses are read apart.
const GAP_REGISTERS: u32 = 8;
const GAP_BITS: u32 = 64;

/// What one request read: a table's bits, or its registers.
enum Data {
    Bits(Vec<bool>),
    Registers(Vec<u16>),
}

/// How many addresses point `p` takes: its registers, or its one bit.
fn width(p: &Point) -> u16 {
    match p.kind {
        Kind::Coil | Kind::Discrete => 1,
        Kind::Holding | Kind::Input => p.registers(),
    }
}

/// `count` addresses of table `kind` from `address`, read in one request. An answer with
/// fewer is an error of the device's (not a panic, which ended the device's polling).
async fn read(c: &mut Client, kind: Kind, address: u16, count: u16) -> Answer<Data> {
    use tokio_modbus::client::Reader;
    let data = match kind {
        Kind::Coil => timed(c.0.read_coils(address, count)).await?.map(Data::Bits),
        Kind::Discrete => timed(c.0.read_discrete_inputs(address, count))
            .await?
            .map(Data::Bits),
        Kind::Input => timed(c.0.read_input_registers(address, count))
            .await?
            .map(Data::Registers),
        Kind::Holding => timed(c.0.read_holding_registers(address, count))
            .await?
            .map(Data::Registers),
    };
    Ok(data.and_then(|d| {
        let got = match &d {
            Data::Bits(b) => b.len(),
            Data::Registers(r) => r.len(),
        };
        if got < count as usize {
            return Err("short answer".to_owned());
        }
        Ok(d)
    }))
}

impl Data {
    /// Point `p`'s value, its first address `at` places into this.
    fn value(&self, p: &Point, at: usize) -> Result<serde_json::Value, String> {
        let short = || "short answer".to_owned();
        let regs = match self {
            Data::Bits(b) => return b.get(at).map(|v| serde_json::json!(v)).ok_or_else(short),
            Data::Registers(r) => r.get(at..at + p.registers() as usize).ok_or_else(short)?,
        };
        let v = p.decode(regs);
        // NaN or infinity (a float32 sensor failed): a bad reading, not a "good" null.
        if !v.is_finite() {
            return Err("not a number".to_owned());
        }
        if p.scale.is_none() && p.offset.is_none() && p.ty != Type::F32 {
            // Unscaled integers stay integers.
            return Ok(serde_json::json!(v as i64));
        }
        // Scaled (or float32) points: round to the decimals the scale and offset imply,
        // dropping the f64 noise they leave (3 × 0.1 → 0.30000000000000004 → 0.3); a
        // float32 register alone gets 6 places.
        let dp = if p.scale.is_some() || p.offset.is_some() {
            decimals(p.scale.unwrap_or(1.0)).max(decimals(p.offset.unwrap_or(0.0)))
        } else {
            6
        };
        Ok(serde_json::json!(round_dp(v, dp)))
    }
}

/// Reads one point.
pub async fn read_point(c: &mut Client, p: &Point) -> Answer<serde_json::Value> {
    let data = read(c, p.kind, p.address, width(p)).await?;
    Ok(data.and_then(|d| d.value(p, 0)))
}

/// Points read with one request.
#[derive(Debug, PartialEq)]
struct Block {
    kind: Kind,
    address: u16,
    count: u16,
    /// The points in it (their places in the device's list).
    points: Vec<usize>,
}

/// The points `ready` (their places in `points`) in as few requests as they take:
/// neighbours of one table together, within the protocol's limits and with no wide gap
/// between them; those `alone` each by itself.
fn blocks(points: &[Point], ready: &[usize], alone: &[bool]) -> Vec<Block> {
    let table = |k: Kind| match k {
        Kind::Holding => 0,
        Kind::Input => 1,
        Kind::Coil => 2,
        Kind::Discrete => 3,
    };
    let mut order = ready.to_vec();
    order.sort_by_key(|&i| (table(points[i].kind), points[i].address, i));
    let mut out: Vec<Block> = Vec::new();
    // Whether the last block takes more points.
    let mut open = false;
    for i in order {
        let p = &points[i];
        let (most, gap) = match p.kind {
            Kind::Coil | Kind::Discrete => (MOST_BITS, GAP_BITS),
            Kind::Holding | Kind::Input => (MOST_REGISTERS, GAP_REGISTERS),
        };
        let (from, to) = (p.address as u32, p.address as u32 + width(p) as u32);
        // (One running past the table's last address is the device's to refuse, by itself.)
        let joins = !alone[i] && to <= 1 << 16;
        if joins
            && open
            && let Some(b) = out.last_mut()
            && b.kind == p.kind
        {
            let start = b.address as u32;
            let end = start + b.count as u32;
            if from <= end + gap && to.max(end) - start <= most {
                b.count = (to.max(end) - start) as u16;
                b.points.push(i);
                continue;
            }
        }
        out.push(Block {
            kind: p.kind,
            address: p.address,
            count: width(p),
            points: vec![i],
        });
        open = joins;
    }
    out
}

/// How a pass over a device's points ended.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Ended {
    /// Every point answered for, with a value or a refusal.
    Whole,
    /// No answer to a request for several points: those are read alone from now on, and the
    /// rest of the pass is to be done over a new connection. (Some devices say nothing when
    /// asked for an address they don't have.)
    Again,
    /// No answer to a request for one point: the device is out of reach.
    NoAnswer,
}

/// A point's place in the device's list, and its value or why it has none.
type Reading = (usize, Result<serde_json::Value, String>);

/// Reads the points `ready` of `points`, neighbours together ([`blocks`]); a request for
/// several that the device refuses is asked for each alone, now and from then on (`alone`).
/// What was read, and how it ended.
async fn read_ready(
    c: &mut Client,
    points: &[Point],
    ready: &[usize],
    alone: &mut [bool],
) -> (Vec<Reading>, Ended) {
    let mut got = Vec::new();
    for b in blocks(points, ready, alone) {
        let several = b.points.len() > 1;
        match read(c, b.kind, b.address, b.count).await {
            Ok(Ok(d)) => got.extend(b.points.iter().map(|&i| {
                let p = &points[i];
                (i, d.value(p, (p.address - b.address) as usize))
            })),
            Ok(Err(_)) if several => {
                for &i in &b.points {
                    alone[i] = true;
                    match read_point(c, &points[i]).await {
                        Ok(r) => got.push((i, r)),
                        Err(_) => return (got, Ended::NoAnswer),
                    }
                }
            }
            Ok(Err(why)) => got.extend(b.points.iter().map(|&i| (i, Err(why.clone())))),
            Err(_) if several => {
                b.points.iter().for_each(|&i| alone[i] = true);
                return (got, Ended::Again);
            }
            Err(_) => return (got, Ended::NoAnswer),
        }
    }
    (got, Ended::Whole)
}

/// Polls a device's points until `stop`, sending each on change (and at least every 10
/// minutes); unreachable, its points go `bad` once (told again until the outbox took them),
/// and it is tried again every 5 s.
pub fn start(node: crate::link::client::LinkClient, dev: Device, stop: Arc<AtomicBool>) {
    crate::link::client::runtime().spawn(poll(node, dev, stop));
}

async fn sleep_or_stop(stop: &AtomicBool, d: Duration) -> bool {
    let end = tokio::time::Instant::now() + d;
    loop {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= end {
            return false;
        }
        tokio::time::sleep((end - now).min(Duration::from_millis(250))).await;
    }
}

/// Every point of `dev` told `bad`, unless this outage's were taken already.
async fn tell_bad(node: &crate::link::client::LinkClient, dev: &Device, outage: &mut Outage) {
    use crate::link::client::Value;
    if !outage.untold() {
        return;
    }
    let bad: Vec<Value> = dev
        .points
        .iter()
        .map(|p| Value {
            name: format!("{}/{}", dev.name, p.name),
            value: serde_json::Value::Null,
            time_ms: 0,
            quality: "bad".into(),
        })
        .collect();
    let n = node.clone();
    let r = tokio::task::spawn_blocking(move || n.send_values(&bad)).await;
    outage.told(matches!(r, Ok(Ok(_))));
}

async fn poll(node: crate::link::client::LinkClient, dev: Device, stop: Arc<AtomicBool>) {
    use crate::link::client::Value;
    let mut client: Option<Client> = None;
    let mut last: Vec<Option<(serde_json::Value, Instant)>> = vec![None; dev.points.len()];
    let mut due: Vec<Instant> = vec![Instant::now(); dev.points.len()];
    // Points not read together with others: the device didn't answer for them so.
    // (Forgotten in an outage: it may have been the device itself.)
    let mut alone = vec![false; dev.points.len()];
    let mut outage = Outage::default();
    let name = |p: &Point| format!("{}/{}", dev.name, p.name);
    while !stop.load(Ordering::Relaxed) && !node.stopped() {
        if client.is_none() {
            match Client::connect(&dev.address, dev.unit).await {
                Ok(c) => client = Some(c),
                Err(e) => {
                    alone.fill(false);
                    if outage.failed() {
                        idn_open_protocol::log::log(&format!("modbus {}: {e}", dev.name));
                        last.iter_mut().for_each(|l| *l = None);
                    }
                    tell_bad(&node, &dev, &mut outage).await;
                    if sleep_or_stop(&stop, Duration::from_secs(5)).await {
                        return;
                    }
                    continue;
                }
            }
        }
        let now = Instant::now();
        let mut send = Vec::new();
        // The points in `send`, forgotten if it isn't taken.
        let mut sent = Vec::new();
        let c = client.as_mut().expect("connected above");
        let ready: Vec<usize> = (0..dev.points.len()).filter(|&i| now >= due[i]).collect();
        let (got, ended) = read_ready(c, &dev.points, &ready, &mut alone).await;
        for (i, r) in got {
            let p = &dev.points[i];
            // (At most a day: a huge setting overflowed the time and panicked.)
            due[i] = now
                + Duration::from_millis(p.every_ms.unwrap_or(dev.every_ms).clamp(50, 86_400_000));
            match r {
                Ok(v) => {
                    // (Up once it answers: connecting alone said nothing about the device
                    // behind a gateway.)
                    outage.answered();
                    let fresh = match &last[i] {
                        None => true,
                        Some((old, at)) => *old != v || at.elapsed() >= Duration::from_secs(600),
                    };
                    if fresh {
                        last[i] = Some((v.clone(), Instant::now()));
                        sent.push(i);
                        send.push(Value {
                            name: name(p),
                            value: v,
                            time_ms: 0,
                            quality: "good".into(),
                        });
                    }
                }
                // The device said no for this point: it goes bad (once), the rest go on.
                Err(why) => {
                    if last[i].as_ref().is_none_or(|(v, _)| !v.is_null()) {
                        idn_open_protocol::log::log(&format!("modbus {}: {why}", name(p)));
                        last[i] = Some((serde_json::Value::Null, Instant::now()));
                        sent.push(i);
                        send.push(Value {
                            name: name(p),
                            value: serde_json::Value::Null,
                            time_ms: 0,
                            quality: "bad".into(),
                        });
                    }
                }
            }
        }
        if !send.is_empty() {
            let n = node.clone();
            let r = tokio::task::spawn_blocking(move || n.send_values(&send)).await;
            // Not taken (the outbox full, the link stopping): forgotten, so sent again next
            // time, not only once changed or 10 minutes on.
            if !matches!(r, Ok(Ok(_))) {
                for i in sent {
                    last[i] = None;
                }
            }
        }
        // (The points it wasn't read for are due still.)
        if ended == Ended::Again {
            client = None;
            continue;
        }
        // No answer (a gateway up, the device behind it silent): its points go bad once,
        // as when it can't be reached, and it is tried again after a moment (
        // connected, timed out, connected again for good, its last values still "good").
        if ended == Ended::NoAnswer {
            client = None;
            alone.fill(false);
            if outage.failed() {
                idn_open_protocol::log::log(&format!("modbus {}: no answer", dev.name));
                last.iter_mut().for_each(|l| *l = None);
            }
            tell_bad(&node, &dev, &mut outage).await;
            if sleep_or_stop(&stop, Duration::from_secs(5)).await {
                return;
            }
            continue;
        }
        let next = due
            .iter()
            .min()
            .copied()
            .unwrap_or(now + Duration::from_secs(1));
        let wait = next
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(20));
        if sleep_or_stop(&stop, wait).await {
            return;
        }
    }
}

/// `modbus.write` `{"device": "plc", "point": "setpoint", "value": 42}`: only a point
/// the machine's own files mark writable, within its min and max.
pub async fn write(devices: &[Device], body: &serde_json::Value) -> io::Result<String> {
    use tokio_modbus::client::Writer;
    let s = |k: &str| {
        body.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()
    };
    let refused =
        |code: Code, m: String| io::Error::new(io::ErrorKind::PermissionDenied, code.why(m));
    let refuse = |m: String| refused(Code::BadRequest, m);
    let dev = devices
        .iter()
        .find(|d| d.name == s("device"))
        .ok_or_else(|| refused(Code::NotFound, format!("no device \"{}\"", s("device"))))?;
    let p = dev
        .points
        .iter()
        .find(|p| p.name == s("point"))
        .ok_or_else(|| refused(Code::NotFound, format!("no point \"{}\"", s("point"))))?;
    if !p.writable {
        return Err(refused(
            Code::NotAllowed,
            format!("{}/{} isn't writable", dev.name, p.name),
        ));
    }
    let v = body
        .get("value")
        .ok_or_else(|| refuse("no value".into()))?
        .clone();
    let mut c = Client::connect(&dev.address, dev.unit).await?;
    let done = match p.kind {
        Kind::Coil => {
            let on = v
                .as_bool()
                .ok_or_else(|| refuse("a coil takes true or false".into()))?;
            timed(c.0.write_single_coil(p.address, on)).await?
        }
        Kind::Holding => {
            let x = v.as_f64().ok_or_else(|| refuse("a number".into()))?;
            if p.min.is_some_and(|m| x < m) || p.max.is_some_and(|m| x > m) {
                return Err(refuse(format!(
                    "{x} is outside {}..{}",
                    p.min.map_or(String::new(), |m| m.to_string()),
                    p.max.map_or(String::new(), |m| m.to_string())
                )));
            }
            let regs = p.encode(x)?;
            if regs.len() == 1 {
                timed(c.0.write_single_register(p.address, regs[0])).await?
            } else {
                timed(c.0.write_multiple_registers(p.address, &regs)).await?
            }
        }
        _ => {
            return Err(refuse(
                "input registers and discrete inputs can't be written".into(),
            ));
        }
    };
    done.map_err(|e| io::Error::other(Code::OutsideFailed.why(e.to_string())))?;
    Ok(format!("{}/{} = {v}", dev.name, p.name))
}

#[doc(hidden)]
pub mod sim {
    //! A Modbus TCP device for tests and the lab (`examples/modbus_sim`): holding
    //! registers and coils, kept in memory.
    use idn_common::sync::LockOk as _;
    use std::collections::{HashMap, HashSet};
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub struct Sim {
        pub regs: Mutex<HashMap<u16, u16>>,
        pub coils: Mutex<HashMap<u16, bool>>,
        /// Addresses it doesn't have: a read of one is refused, or with `silent` not
        /// answered (the connection closed).
        pub missing: Mutex<HashSet<u16>>,
        pub silent: AtomicBool,
        /// The reads asked for: from which address, how many.
        pub reads: Mutex<Vec<(u16, u16)>>,
    }

    /// Serves on a free port; returns its address.
    pub fn start(sim: Arc<Sim>) -> String {
        start_on(sim, "127.0.0.1:0")
    }

    /// Serves on `addr`; returns the address bound.
    pub fn start_on(sim: Arc<Sim>, addr: &str) -> String {
        let l = std::net::TcpListener::bind(addr).unwrap();
        let addr = l.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let sim = sim.clone();
                std::thread::spawn(move || serve(s, sim));
            }
        });
        addr
    }

    fn serve(mut s: std::net::TcpStream, sim: Arc<Sim>) {
        loop {
            let mut h = [0u8; 8];
            if s.read_exact(&mut h).is_err() {
                return;
            }
            let len = u16::from_be_bytes([h[4], h[5]]) as usize;
            // (A length under 6 underflowed or read past the request.)
            if len < 6 {
                return;
            }
            let mut b = vec![0u8; len - 2];
            if s.read_exact(&mut b).is_err() {
                return;
            }
            let fc = h[7];
            let a = u16::from_be_bytes([b[0], b[1]]);
            // (At most a Modbus read's 2000; `a + i` and `n * 2` can't overflow then.)
            let n = u16::from_be_bytes([b[2], b[3]]).min(2000);
            if a.checked_add(n).is_none() {
                return;
            }
            let mut refuse = |code: u8| {
                let mut out = h[..7].to_vec();
                out[4..6].copy_from_slice(&3u16.to_be_bytes());
                out.extend_from_slice(&[fc | 0x80, code]);
                s.write_all(&out).is_ok()
            };
            if (1..=4).contains(&fc) {
                sim.reads.lock_ok().push((a, n));
                let missing = sim.missing.lock_ok();
                if (a..a + n).any(|x| missing.contains(&x)) {
                    if sim.silent.load(Ordering::Relaxed) || !refuse(2) {
                        return;
                    }
                    continue;
                }
            }
            let body: Vec<u8> = match fc {
                3 | 4 => {
                    let r = sim.regs.lock_ok();
                    let mut o = vec![(n * 2) as u8];
                    for i in 0..n {
                        o.extend_from_slice(&r.get(&(a + i)).copied().unwrap_or(0).to_be_bytes());
                    }
                    o
                }
                1 | 2 => {
                    let c = sim.coils.lock_ok();
                    let mut o = vec![n.div_ceil(8) as u8];
                    o.extend(vec![0u8; n.div_ceil(8) as usize]);
                    for i in 0..n {
                        if c.get(&(a + i)).copied().unwrap_or(false) {
                            o[1 + i as usize / 8] |= 1 << (i % 8);
                        }
                    }
                    o
                }
                6 => {
                    sim.regs.lock_ok().insert(a, n);
                    b[..4].to_vec()
                }
                5 => {
                    sim.coils.lock_ok().insert(a, b[2] == 0xff);
                    b[..4].to_vec()
                }
                16 => {
                    let mut r = sim.regs.lock_ok();
                    for i in 0..n {
                        let o = 5 + i as usize * 2;
                        r.insert(a + i, u16::from_be_bytes([b[o], b[o + 1]]));
                    }
                    b[..4].to_vec()
                }
                _ => {
                    refuse(1);
                    continue;
                }
            };
            let mut out = h[..7].to_vec();
            out[4..6].copy_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            out.push(fc);
            out.extend_from_slice(&body);
            if s.write_all(&out).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::sync::LockOk as _;

    fn point(ty: Type, order: Order, scale: Option<f64>) -> Point {
        Point {
            name: "p".into(),
            kind: Kind::Holding,
            address: 10,
            ty,
            order,
            scale,
            offset: None,
            writable: true,
            min: Some(-1000.0),
            max: Some(100000.0),
            every_ms: None,
        }
    }

    #[test]
    fn scale_decimals_and_rounding_drop_f64_noise() {
        assert_eq!(decimals(0.1), 1);
        assert_eq!(decimals(0.01), 2);
        assert_eq!(decimals(0.25), 2);
        assert_eq!(decimals(1.0), 0);
        assert_eq!(decimals(0.001), 3);
        // u16 × 0.1 in f64 leaves noise; rounding to the scale's 1 decimal cleans it.
        assert_eq!(round_dp(3.0 * 0.1, 1), 0.3);
        assert_eq!(round_dp(17.0 * 0.1, 1), 1.7);
        // A large magnitude keeps all its integer digits.
        assert_eq!(round_dp(12_345_678.1, 1), 12_345_678.1);
        assert_eq!(round_dp(1_000_000_000.0, 2), 1_000_000_000.0);
    }

    #[test]
    fn values_and_word_orders_round_trip() {
        for (ty, v) in [
            (Type::U16, 515.0),
            (Type::I16, -12.0),
            (Type::U32, 70000.0),
            (Type::I32, -70000.0),
            (Type::F32, 72.5),
        ] {
            for order in [Order::Big, Order::Little] {
                let p = point(ty, order, None);
                assert_eq!(p.decode(&p.encode(v).unwrap()), v, "{ty:?} {order:?}");
            }
        }
        let p = point(Type::U16, Order::Big, Some(0.1));
        assert_eq!(p.encode(72.5).unwrap(), vec![725]);
        assert!((p.decode(&[725]) - 72.5).abs() < 1e-9);
        assert!(point(Type::U16, Order::Big, None).encode(70000.0).is_err());
    }

    #[tokio::test]
    async fn a_device_reads_and_writes_only_what_is_allowed() {
        let s = Arc::new(sim::Sim::default());
        s.regs.lock_ok().insert(10, 725);
        let addr = sim::start(s.clone());
        let mut c = Client::connect(&addr, 1).await.unwrap();
        let mut p = point(Type::U16, Order::Big, Some(0.1));
        assert_eq!(
            read_point(&mut c, &p).await.unwrap().unwrap(),
            serde_json::json!(72.5)
        );
        let mut dev = Device {
            enabled: true,
            name: "plc".into(),
            address: addr,
            unit: 1,
            every_ms: 100,
            points: vec![p.clone()],
        };
        let body =
            |v: serde_json::Value| serde_json::json!({"device": "plc", "point": "p", "value": v});
        write(std::slice::from_ref(&dev), &body(serde_json::json!(80.0)))
            .await
            .unwrap();
        assert_eq!(s.regs.lock_ok()[&10], 800);
        assert!(
            write(
                std::slice::from_ref(&dev),
                &body(serde_json::json!(200000.0))
            )
            .await
            .is_err(),
            "over max"
        );
        p.writable = false;
        dev.points = vec![p];
        let e = write(std::slice::from_ref(&dev), &body(serde_json::json!(1.0)))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("isn't writable"), "{e}");
        assert_eq!(s.regs.lock_ok()[&10], 800);
    }

    fn at(name: &str, kind: Kind, address: u16, ty: Type) -> Point {
        Point {
            name: name.into(),
            kind,
            address,
            ..point(ty, Order::Big, None)
        }
    }

    /// Neighbours of one table are read together, whatever their order in the settings; a
    /// wide gap, the protocol's limit, another table and a point read alone begin another.
    #[test]
    fn neighbouring_points_are_read_in_one_request() {
        let points = [
            at("c", Kind::Holding, 104, Type::U32),
            at("a", Kind::Holding, 100, Type::U16),
            at("b", Kind::Holding, 101, Type::F32),
            // Eight addresses nobody uses before this one, then nine.
            at("d", Kind::Holding, 114, Type::U16),
            at("e", Kind::Holding, 124, Type::U16),
            at("i", Kind::Input, 100, Type::U16),
            at("x", Kind::Coil, 0, Type::U32),
            at("y", Kind::Coil, 9, Type::U16),
            // Past the last address: by itself.
            at("z", Kind::Holding, 65535, Type::U32),
        ];
        let ready: Vec<usize> = (0..points.len()).collect();
        let mut alone = vec![false; points.len()];
        let of = |alone: &[bool]| -> Vec<(u16, u16, Vec<usize>)> {
            blocks(&points, &ready, alone)
                .into_iter()
                .map(|b| (b.address, b.count, b.points))
                .collect()
        };
        assert_eq!(
            of(&alone),
            [
                (100, 15, vec![1, 2, 0, 3]),
                (124, 1, vec![4]),
                (65535, 2, vec![8]),
                (100, 1, vec![5]),
                (0, 10, vec![6, 7]),
            ]
        );
        alone[2] = true;
        assert_eq!(
            of(&alone)[..3],
            [(100, 1, vec![1]), (101, 2, vec![2]), (104, 11, vec![0, 3]),]
        );
        // The most registers one request may ask for.
        let many: Vec<Point> = (0..200)
            .map(|i| at("p", Kind::Holding, i, Type::U16))
            .collect();
        let all: Vec<usize> = (0..many.len()).collect();
        let b = blocks(&many, &all, &vec![false; many.len()]);
        assert_eq!(
            b.iter().map(|b| (b.address, b.count)).collect::<Vec<_>>(),
            [(0, 125), (125, 75)]
        );
    }

    /// A request for several points the device refuses is made again for each: only the one
    /// it doesn't have is bad, and they are read alone from then on. One it doesn't answer:
    /// the same, over a new connection.
    #[tokio::test]
    async fn a_refused_block_is_read_point_by_point() {
        let s = Arc::new(sim::Sim::default());
        for (a, v) in [(10, 1), (12, 3), (14, 5)] {
            s.regs.lock_ok().insert(a, v);
        }
        s.coils.lock_ok().insert(3, true);
        let addr = sim::start(s.clone());
        let points = [
            at("a", Kind::Holding, 10, Type::U16),
            at("b", Kind::Holding, 12, Type::U16),
            at("c", Kind::Holding, 14, Type::U16),
            at("on", Kind::Coil, 3, Type::U16),
            at("off", Kind::Coil, 5, Type::U16),
        ];
        let ready = [0, 1, 2, 3, 4];
        let mut alone = [false; 5];
        let mut c = Client::connect(&addr, 1).await.unwrap();
        let (got, ended) = read_ready(&mut c, &points, &ready, &mut alone).await;
        assert_eq!(ended, Ended::Whole);
        let good = |v: serde_json::Value| Ok::<_, String>(v);
        assert_eq!(
            got,
            [
                (0, good(1.into())),
                (1, good(3.into())),
                (2, good(5.into())),
                (3, good(true.into())),
                (4, good(false.into())),
            ]
        );
        assert_eq!(*s.reads.lock_ok(), [(10, 5), (3, 3)]);
        // An address in the gap missing: refused together, each good alone.
        s.missing.lock_ok().insert(13);
        s.reads.lock_ok().clear();
        let (got, ended) = read_ready(&mut c, &points, &ready, &mut alone).await;
        assert_eq!(ended, Ended::Whole);
        assert!(
            got.len() == 5 && got.iter().all(|(_, r)| r.is_ok()),
            "{got:?}"
        );
        assert_eq!(alone, [true, true, true, false, false]);
        s.missing.lock_ok().insert(12);
        s.reads.lock_ok().clear();
        let (got, _) = read_ready(&mut c, &points, &ready, &mut alone).await;
        assert_eq!(*s.reads.lock_ok(), [(10, 1), (12, 1), (14, 1), (3, 3)]);
        assert!(got[0].1.is_ok() && got[1].1.is_err() && got[2].1.is_ok());
        // Not answered at all: told apart from a device that is gone.
        s.silent.store(true, Ordering::Relaxed);
        s.missing.lock_ok().remove(&12);
        alone.fill(false);
        let (got, ended) = read_ready(&mut c, &points, &ready, &mut alone).await;
        assert_eq!((got.len(), ended), (0, Ended::Again));
        assert_eq!(alone, [true, true, true, false, false]);
        let mut c = Client::connect(&addr, 1).await.unwrap();
        let (got, ended) = read_ready(&mut c, &points, &ready, &mut alone).await;
        assert_eq!((got.len(), ended), (5, Ended::Whole));
        s.missing.lock_ok().insert(10);
        let (got, ended) = read_ready(&mut c, &points, &ready, &mut alone).await;
        assert_eq!((got.len(), ended), (0, Ended::NoAnswer));
    }

    /// A float32 register reading NaN (a failed sensor) is a bad reading, not a "good"
    /// null.
    #[tokio::test]
    async fn a_float_that_is_not_a_number_reads_bad() {
        let s = Arc::new(sim::Sim::default());
        s.regs.lock_ok().insert(10, 0x7FC0);
        s.regs.lock_ok().insert(11, 0x0000);
        let addr = sim::start(s.clone());
        let mut c = Client::connect(&addr, 1).await.unwrap();
        let p = point(Type::F32, Order::Big, None);
        let r = read_point(&mut c, &p).await.unwrap();
        assert_eq!(r, Err("not a number".to_owned()));
    }
}
