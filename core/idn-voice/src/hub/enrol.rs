//! The enrolment try limiter (§V.13.1): wrong enrolment codes in the last minute, by
//! address and site-wide.

use super::now_ms;
use idn_open_protocol::trust::codes::{AddressFails, Reserved};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// Wrong enrolment codes in the last minute (§V.13.1): by address (the one limiter of
/// typed codes, [`AddressFails`]: IPv6 by its /64, as one host has a whole one) and
/// site-wide. Behind a tunnel every app shares the tunnel's address: the site-wide count
/// is what holds there. A try is counted before its code is checked (tries made at once
/// can't pass the limit together) and taken back when it was right.
pub(crate) struct EnrolTries {
    by: AddressFails,
    all: VecDeque<Instant>,
    pruned: Option<Instant>,
}

impl Default for EnrolTries {
    fn default() -> Self {
        EnrolTries {
            by: AddressFails::with_limits(1, MINUTE),
            all: VecDeque::new(),
            pruned: None,
        }
    }
}

/// A try counted by [`EnrolTries::attempt`].
pub(crate) struct EnrolTry {
    at: Instant,
    by: Reserved,
}

const MINUTE: Duration = Duration::from_secs(60);
/// How often addresses with nothing in the last minute are forgotten.
const PRUNE_EVERY: Duration = Duration::from_secs(10);

fn forget_old(q: &mut VecDeque<Instant>, now: Instant) {
    while q.front().is_some_and(|t| now.duration_since(*t) > MINUTE) {
        q.pop_front();
    }
}

/// Unix seconds now, as [`AddressFails`] counts.
fn now_s() -> u64 {
    (now_ms() / 1000).max(0) as u64
}

impl EnrolTries {
    /// Whether `ip` may try a code now (fewer than `per_ip` wrong from its address and
    /// `all` site-wide this minute): the try's mark when it may, counted as wrong until
    /// [`Self::succeeded`] takes that mark back.
    pub fn attempt(&mut self, ip: IpAddr, per_ip: u32, all: u32) -> Option<EnrolTry> {
        let now = Instant::now();
        forget_old(&mut self.all, now);
        if self.all.len() >= all as usize {
            return None;
        }
        self.by.set_limits(per_ip as usize, MINUTE);
        let by = self.by.reserve(ip, now_s()).ok()?;
        self.all.push_back(now);
        Some(EnrolTry { at: now, by })
    }

    /// The try `t` was right: that one try isn't counted (the address's other wrong ones,
    /// and other addresses', still are).
    pub fn succeeded(&mut self, t: EnrolTry) {
        self.by.settle(t.by);
        if let Some(i) = self.all.iter().rposition(|x| *x == t.at) {
            self.all.remove(i);
        }
    }

    /// Addresses with nothing in the last minute forgotten (from the tick, every
    /// [`PRUNE_EVERY`]).
    pub fn prune(&mut self) {
        let now = Instant::now();
        if self
            .pruned
            .is_some_and(|t| now.duration_since(t) < PRUNE_EVERY)
        {
            return;
        }
        self.pruned = Some(now);
        self.by.prune(now_s());
        forget_old(&mut self.all, now);
    }
}
