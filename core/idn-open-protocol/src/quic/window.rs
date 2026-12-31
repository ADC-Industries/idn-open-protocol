//! How a media connection's sending side is held back, and how it is acknowledged.
//!
//! Live sound is a small steady stream. The usual congestion control takes each lost
//! packet for a full path and halves its window, down to two packets, and a small steady
//! stream never grows it again (it is not the window that limits it). At two packets
//! one packet on its way leaves no room for the next: the sender stops until that one
//! is acknowledged, and the receiver holds the acknowledgement of a lone packet back
//! for up to 25 ms. Each waits for the other, and the sound is that late.
//!
//! So the window of a media connection has a floor: the few packets any new connection
//! may send at once. Above the floor the usual control decides as ever.

use quinn::congestion::{Controller, ControllerFactory, CubicConfig};
use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The floor in full packets by default: what a new connection begins with.
pub(crate) const FLOOR_PACKETS: u64 = 10;
/// The most the floor may be set to.
const FLOOR_MOST: u64 = 64;

/// The usual congestion control with a floor under its window.
struct Floored {
    inner: Box<dyn Controller>,
    mtu: u64,
    packets: u64,
}

impl Floored {
    fn floor(&self) -> u64 {
        self.packets * self.mtu
    }
}

impl Controller for Floored {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &quinn_proto::RttEstimator,
    ) {
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu);
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.inner.window().max(self.floor())
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Floored {
            inner: self.inner.clone_box(),
            mtu: self.mtu,
            packets: self.packets,
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window().max(self.floor())
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Makes the usual control with a floor of `packets` full packets under its window.
struct FlooredConfig {
    packets: u64,
}

impl ControllerFactory for FlooredConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Floored {
            inner: Arc::new(CubicConfig::default()).build(now, current_mtu),
            mtu: u64::from(current_mtu),
            packets: self.packets,
        })
    }
}

/// A number a switch gives, if it is one from `least` to `most`.
fn number(name: &str, least: u64, most: u64) -> Option<u64> {
    let v = idn_common::switches::value(name)?;
    v.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| (least..=most).contains(n))
}

/// Sets up the sending side of a media connection: the floor under its window
/// (`IDN_MEDIA_WINDOW_PACKETS`: full packets, 10 by default; 2 is the usual control's
/// own), and, only when asked (`IDN_MEDIA_ACK_MS`), the longest the receiver may hold
/// an acknowledgement back.
pub(crate) fn for_media(t: &mut quinn::TransportConfig) {
    let packets = number("IDN_MEDIA_WINDOW_PACKETS", 2, FLOOR_MOST).unwrap_or(FLOOR_PACKETS);
    if packets > 2 {
        t.congestion_controller_factory(Arc::new(FlooredConfig { packets }));
    }
    if let Some(ms) = number("IDN_MEDIA_ACK_MS", 1, 25) {
        let mut ack = quinn::AckFrequencyConfig::default();
        ack.max_ack_delay(Some(Duration::from_millis(ms)));
        t.ack_frequency_config(Some(ack));
    }
}

/// With `IDN_MEDIA_TRACE`: says once a second, until the connection ends, what its
/// sending side is held to and what it has lost. Inside the runtime.
pub(crate) fn trace(conn: &quinn::Connection, what: &str) {
    if !idn_common::switches::on("IDN_MEDIA_TRACE") {
        return;
    }
    let (conn, what) = (conn.clone(), what.to_owned());
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = conn.closed() => break,
                _ = every.tick() => {}
            }
            let p = conn.stats().path;
            crate::log::log(&format!(
                "media connection {what} to {}: window {} bytes ({:.1} packets), lost {} packets, held back {} \
                 times, round trip {:.2} ms",
                conn.remote_address(),
                p.cwnd,
                p.cwnd as f64 / f64::from(p.current_mtu.max(1)),
                p.lost_packets,
                p.congestion_events,
                p.rtt.as_secs_f64() * 1e3,
            ));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After loss upon loss the usual control is down to two packets; with the floor
    /// the window stays at the floor, and above the floor it is the usual control's.
    #[test]
    fn the_window_never_falls_below_the_floor() {
        const MTU: u16 = 1200;
        let start = Instant::now();
        let mut plain = Arc::new(CubicConfig::default()).build(start, MTU);
        let mut floored = Arc::new(FlooredConfig { packets: 10 }).build(start, MTU);
        assert_eq!(floored.window(), plain.window().max(12_000));
        for k in 1..40u64 {
            let now = start + Duration::from_millis(200 * k);
            let sent = now - Duration::from_millis(10);
            plain.on_congestion_event(now, sent, false, 1200);
            floored.on_congestion_event(now, sent, false, 1200);
            assert!(floored.window() >= 12_000, "after {k} losses");
            assert_eq!(floored.window(), plain.window().max(12_000));
        }
        assert_eq!(
            plain.window(),
            2 * u64::from(MTU),
            "the usual control's own"
        );
        assert_eq!(floored.window(), 12_000);
        // A larger packet size raises the floor with it; a copy keeps the floor.
        floored.on_mtu_update(1400);
        assert_eq!(floored.clone_box().window(), 14_000);
    }
}
