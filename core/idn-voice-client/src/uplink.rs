//! How long what was handed to a connection may take to go out, on the slowest uplink the
//! library allows for: a `ping` behind it is answered only after it.

use std::time::Duration;
use tokio::time::Instant;

/// The least uplink a `ping` is given time for, bytes a second (32 kbit/s): one behind
/// a held talk's burst (sent at 4× real time) waits for it to go out first, and a slow
/// uplink is not taken for a dead one (it was, again and again, with the
/// backlog sent once more each time).
const FLOOR: u64 = 4_000;

/// What a message costs the uplink beyond its payload, bytes: the WebSocket's or the
/// link's framing, the encryption's, and its part of the packets' own headers. (A voice
/// packet is no larger than that: with the payload alone counted, a link still sending
/// was given half the time it needed.)
const OVERHEAD: u64 = 60;

/// The time `bytes` take at the [`FLOOR`].
fn takes(bytes: u64) -> Duration {
    Duration::from_micros(bytes.saturating_mul(1_000_000 / FLOOR))
}

/// A `ping` sent (or one a full writer didn't take): when, the bytes handed over up to
/// it, and when those are out at the latest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ping {
    pub at: Instant,
    pub bytes: u64,
    out_by: Instant,
}

impl Ping {
    /// One with nothing ahead of it.
    #[cfg(test)]
    pub fn at(at: Instant, bytes: u64) -> Ping {
        Ping {
            at,
            bytes,
            out_by: at,
        }
    }
}

/// One connection's uplink: the bytes handed to its writer and those the server is known
/// to have.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Uplink {
    written: u64,
    /// When all written is out at the latest. (Live talk goes out as it is spoken: little
    /// or nothing waits, so a link that dies under it is still noticed in seconds.)
    out_by: Instant,
    /// The bytes up to the last `ping` answered, and when its answer came.
    confirmed: u64,
    confirmed_at: Instant,
}

impl Uplink {
    /// A connection made `now`.
    pub fn new(now: Instant) -> Uplink {
        Uplink {
            written: 0,
            out_by: now,
            confirmed: 0,
            confirmed_at: now,
        }
    }

    /// A message of `payload` bytes handed to the writer.
    pub fn wrote(&mut self, payload: usize, now: Instant) {
        let n = payload as u64 + OVERHEAD;
        self.written += n;
        self.out_by = self.out_by.max(now) + takes(n);
    }

    /// A `ping` as it goes `now`, behind all written.
    pub fn ping(&self, now: Instant) -> Ping {
        Ping {
            at: now,
            bytes: self.written,
            out_by: self.out_by.max(now),
        }
    }

    /// The answer to `ping` came: what went before it arrived, and only the rest is still
    /// on its way.
    pub fn pong(&mut self, ping: Ping, now: Instant) {
        self.confirmed = ping.bytes;
        self.confirmed_at = now;
        self.out_by = now + takes(self.written.saturating_sub(ping.bytes));
    }

    /// When all that went ahead of the unanswered `ping` is out at the latest: counted
    /// again from the last answer that came after it went.
    pub fn out_by(&self, ping: Ping) -> Instant {
        if ping.at <= self.confirmed_at {
            self.confirmed_at + takes(ping.bytes.saturating_sub(self.confirmed))
        } else {
            ping.out_by
        }
    }
}
