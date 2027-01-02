//! Protecting live video (§E.12.5): transfers slow down while live sessions report
//! trouble; a shared token bucket caps them, and LEDBAT backs them off as queueing grows.

use super::*;

/// When live media sessions last reported trouble (losses, skipped frames): any session,
/// and by the peer device's fingerprint where it is known (link sessions with enrolled
/// devices). (Not the time of day: a clock set back held every transfer slowed until it
/// had caught up.)
pub(super) struct Trouble {
    pub(super) any: Option<Instant>,
    pub(super) by_device: BTreeMap<String, Instant>,
}

pub(super) static TROUBLE: Mutex<Trouble> = Mutex::new(Trouble {
    any: None,
    by_device: BTreeMap::new(),
});

/// How long transfers stay slowed after the last trouble report.
pub(super) const TROUBLE_HOLD: Duration = Duration::from_secs(5);

/// A live media session lost or skipped frames, with the device `peer` (its
/// fingerprint) if known: transfers slow down, as [`TroubleResponse`] says (§E.12.5).
pub(crate) fn video_trouble(peer: Option<&str>) {
    let now = Instant::now();
    let mut t = TROUBLE.lock_ok();
    t.any = Some(now);
    if let Some(fp) = peer {
        t.by_device.insert(fp.to_owned(), now);
    }
    t.by_device.retain(|_, at| at.elapsed() < TROUBLE_HOLD);
}

/// Whether trouble was reported within [`TROUBLE_HOLD`]: with device `peer`, or with
/// any session for `None`.
pub(super) fn trouble_with(peer: Option<&str>) -> bool {
    let t = TROUBLE.lock_ok();
    let at = match peer {
        None => t.any,
        Some(fp) => t.by_device.get(fp).copied(),
    };
    at.is_some_and(|at| at.elapsed() < TROUBLE_HOLD)
}

/// A token bucket shared by all transfers: the application's cap.
#[derive(Default)]
pub(super) struct TokenBucket {
    pub(super) state: tokio::sync::Mutex<Option<(f64, Instant)>>, // (tokens, last refill)
}

impl TokenBucket {
    pub(super) async fn take(&self, n: u64, rate: f64) {
        loop {
            let wait = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let (tokens, last) = st.get_or_insert((0.0, now));
                let dt = now.duration_since(*last).as_secs_f64();
                *last = now;
                // At most a second's worth saved, but always room for one take: a cap
                // below one chunk per second used to wait forever.
                *tokens = (*tokens + dt * rate).min(rate.max(n as f64));
                if *tokens >= n as f64 {
                    *tokens -= n as f64;
                    return;
                }
                Duration::from_secs_f64((n as f64 - *tokens) / rate)
            };
            tokio::time::sleep(wait.min(Duration::from_millis(200))).await;
        }
    }
}

/// One transfer's own pacing: its recent speed, and while slowed, half the speed it had
/// when the trouble began (at least 256 kB/s).
pub(super) struct Pace {
    pub(super) started: Instant,
    pub(super) sent: u64,
    /// Bytes per second while slowed, and that slowdown's own bucket.
    pub(super) slowed: Option<(f64, TokenBucket)>,
}

impl Default for Pace {
    fn default() -> Self {
        Pace {
            started: Instant::now(),
            sent: 0,
            slowed: None,
        }
    }
}

impl Pace {
    pub(super) async fn next(&mut self, n: u64, slow: bool) {
        if !slow {
            self.slowed = None;
        } else if self.slowed.is_none() {
            let speed = self.sent as f64 / self.started.elapsed().as_secs_f64().max(0.1);
            self.slowed = Some(((speed / 2.0).max(256.0 * 1024.0), TokenBucket::default()));
        }
        if let Some((rate, bucket)) = &self.slowed {
            bucket.take(n, *rate).await;
        }
        // The speed over the last few seconds, for the next slowdown.
        if self.started.elapsed() > Duration::from_secs(3) && self.slowed.is_none() {
            (self.started, self.sent) = (Instant::now(), 0);
        }
        self.sent += n;
    }
}

/// LEDBAT (RFC 6817), a background congestion controller: it fills an idle path but
/// backs off as soon as queueing delay grows, leaving the capacity to interactive and
/// live traffic. The queueing delay is taken as the smoothed RTT above the lowest of the last
/// few minutes ([`LowestRtt`]).
#[derive(Debug, Clone)]
pub(super) struct Ledbat {
    pub(super) window: u64,
    pub(super) mtu: u64,
    /// Slow start until the first sign of queueing or loss.
    pub(super) slow_start: bool,
    pub(super) recovery_start: Instant,
    pub(super) lowest: LowestRtt,
}

/// Extra queueing delay LEDBAT aims at (RFC 6817 allows up to 100 ms; a LAN needs less).
pub(super) const LEDBAT_TARGET: Duration = Duration::from_millis(25);

/// How long a round trip counts for the lowest: for this period and the next one.
pub(super) const LOWEST_PERIOD: Duration = Duration::from_secs(90);

/// How many round trips a transfer pauses to measure the path without its own queue: the
/// smoothed round trip follows over about as many acknowledgements.
const MEASURE_TRIPS: u32 = 20;

/// The lowest smoothed round trip of this [`LOWEST_PERIOD`] and the last: the path's own
/// delay. (With the lowest of the whole connection, a path whose delay rose for good was taken
/// for one long queue, and the transfer crept on with two packets a round trip.)
///
/// LEDBAT keeps a queue of its own, so after two periods none is left without it, and taken
/// for the path's delay it would grow by [`LEDBAT_TARGET`] each time. Before the lowest rises
/// the transfer therefore all but pauses for [`MEASURE_TRIPS`], and the queue drains.
#[derive(Debug, Clone)]
pub(super) struct LowestRtt {
    this: Duration,
    last: Duration,
    since: Instant,
    /// The lowest known to hold no queue of the transfer's own.
    sure: Duration,
    /// Measuring until then.
    measuring: Option<Instant>,
}

impl LowestRtt {
    pub(super) fn new(now: Instant) -> LowestRtt {
        LowestRtt {
            this: Duration::MAX,
            last: Duration::MAX,
            since: now,
            sure: Duration::MAX,
            measuring: None,
        }
    }

    /// Takes the smoothed round trip at `now`: the lowest.
    fn update(&mut self, rtt: Duration, now: Instant) -> Duration {
        self.sure = self.sure.min(rtt);
        self.this = self.this.min(rtt);
        if now.saturating_duration_since(self.since) >= LOWEST_PERIOD {
            (self.last, self.this, self.since) = (self.this, rtt, now);
            if self.last > self.sure.saturating_add(LEDBAT_TARGET / 2) {
                self.measuring = Some(now + rtt * MEASURE_TRIPS);
            }
        }
        let lowest = self.this.min(self.last);
        if self.measuring.is_some_and(|until| now >= until) {
            self.measuring = None;
            self.sure = lowest;
        }
        lowest
    }
}

impl Ledbat {
    pub(super) fn new(now: Instant, mtu: u64) -> Ledbat {
        Ledbat {
            window: 10 * mtu,
            mtu,
            slow_start: true,
            recovery_start: now,
            lowest: LowestRtt::new(now),
        }
    }

    /// `bytes` sent at `sent` were acknowledged at `now`, with the smoothed round trip `rtt`.
    pub(super) fn acked(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: Duration,
    ) {
        let queueing = rtt.saturating_sub(self.lowest.update(rtt, now));
        if app_limited || sent <= self.recovery_start || self.lowest.measuring.is_some() {
            return;
        }
        let target = LEDBAT_TARGET.as_secs_f64();
        if self.slow_start {
            if queueing.as_secs_f64() < target / 2.0 {
                self.window += bytes;
                return;
            }
            self.slow_start = false;
        }
        // RFC 6817 §2.4.2: cwnd += GAIN * off_target * bytes * MSS / cwnd.
        let off_target = (target - queueing.as_secs_f64()) / target;
        let delta = off_target * bytes as f64 * self.mtu as f64 / self.window as f64;
        let w = (self.window as f64 + delta.min(bytes as f64)).max(2.0 * self.mtu as f64);
        self.window = w as u64;
    }
}

impl Controller for Ledbat {
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &quinn_proto::RttEstimator,
    ) {
        self.acked(now, sent, bytes, app_limited, rtt.get());
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        _persistent: bool,
        _lost_bytes: u64,
    ) {
        if sent <= self.recovery_start {
            return;
        }
        self.recovery_start = now;
        self.slow_start = false;
        self.window = (self.window / 2).max(2 * self.mtu);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu as u64;
        self.window = self.window.max(2 * self.mtu);
    }

    fn window(&self) -> u64 {
        if self.lowest.measuring.is_some() {
            2 * self.mtu
        } else {
            self.window
        }
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        10 * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

pub(super) struct LedbatConfig;

impl ControllerFactory for LedbatConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Ledbat::new(now, current_mtu as u64))
    }
}
