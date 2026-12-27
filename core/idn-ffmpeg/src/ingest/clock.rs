//! A stream's own times as timestamps on one line, followed as its sender's clock drifts.

/// The stream's times (each stream's pts in its time base) as timestamps (100 ns since
/// 1970) on one line: the first is now, the rest follow the stream's own clock, so sound
/// and pictures keep the relation the encoder gave them however far apart the container
/// carries them (MPEG-TS often has the sound hundreds of ms away from its pictures: by
/// their arrival the sound was 85–215 ms late).
///
/// The line follows the sender's clock, which runs at its own rate (an encoder's crystal,
/// tens of ppm off ours: a third of a second an hour): where it should be is where the
/// earliest arrivals of the last [`DRIFT_WINDOW`] put it (a packet can come late, never
/// early: the earliest are those the network held least), and it moves there by at most
/// [`DRIFT_SLEW_PPM`] of the time passing. The stamps so stay within the network's jitter
/// of the arrivals, without steps, instead of drifting up to 2 s off before starting
/// over. Arrivals more than [`DRIFT_SNAP`] off the line (a start that came in a burst, a
/// path that changed, a sender over 500 ppm off) move it there at once. Started over at
/// once when the stream's clock jumps (over 2 s off now: a restart, a wrap).
#[derive(Default)]
pub(super) struct StreamClock {
    /// (the stream's time, the timestamp it was given), 100 ns.
    base: Option<(i64, i64)>,
    /// Where the arrivals put the timestamp of the stream's time `base.0`.
    earliest: Earliest,
    /// When the latest time was stamped (100 ns since 1970).
    last: Option<i64>,
}

/// How long a [`StreamClock`] looks back for its earliest arrivals (100 ns units: 10 s).
const DRIFT_WINDOW: i64 = 100_000_000;
/// The stretches its earliest arrival is kept for (100 ns units: 1 s), of which
/// [`DRIFT_WINDOW`] holds ten.
const DRIFT_BUCKET: i64 = 10_000_000;
/// The fastest a [`StreamClock`] moves its line towards the arrivals (ppm of the time
/// passing: 0.5 ms a second).
const DRIFT_SLEW_PPM: i64 = 500;
/// The arrivals further from the line than this (100 ns units: 50 ms) move it there at
/// once: not drift, which the slewing keeps well within it.
const DRIFT_SNAP: i64 = 500_000;
/// A stream time this far from now (100 ns units: 2 s) is a jump: started over.
const STREAM_JUMP: i64 = 20_000_000;

impl StreamClock {
    pub(super) fn stamp(&mut self, pts: Option<i64>, tb: (i32, i32)) -> i64 {
        self.stamp_at(pts, tb, idn_open_protocol::api::timestamp_now())
    }

    /// [`StreamClock::stamp`] arrived at `now` (100 ns since 1970).
    fn stamp_at(&mut self, pts: Option<i64>, tb: (i32, i32), now: i64) -> i64 {
        let Some(pts) = pts else { return now };
        // In i128: a stream's pts is whatever it says (an extreme one must not overflow).
        let t = pts as i128 * tb.0 as i128 * 10_000_000 / tb.1.max(1) as i128;
        let t = t.clamp(i64::MIN as i128 / 4, i64::MAX as i128 / 4) as i64;
        match self.base {
            Some((s, b))
                if (b as i128 + t as i128 - s as i128 - now as i128).abs()
                    < STREAM_JUMP as i128 =>
            {
                // Within 2 s of now, so none of this overflows: the line that would
                // stamp this packet with its arrival.
                self.earliest.note(now, now - (t - s));
                let passed = self.last.map_or(0, |l| now.saturating_sub(l).max(0));
                let to = self.earliest.least().unwrap_or(b);
                // Further off than drift: the stream's start came in a burst (a server's
                // buffered pictures, late against the rest), or its path changed: there
                // at once.
                let b = if to.abs_diff(b) > DRIFT_SNAP as u64 {
                    to
                } else {
                    slewed_toward(b, to, passed)
                };
                self.base = Some((s, b));
                self.last = Some(now);
                b + t - s
            }
            _ => {
                self.base = Some((t, now));
                self.earliest = Earliest::default();
                self.earliest.note(now, now);
                self.last = Some(now);
                now
            }
        }
    }
}

/// `from` moved towards `to` by at most [`DRIFT_SLEW_PPM`] of `passed` (100 ns units).
fn slewed_toward(from: i64, to: i64, passed: i64) -> i64 {
    let most = passed.saturating_mul(DRIFT_SLEW_PPM) / 1_000_000;
    from.saturating_add(to.saturating_sub(from).clamp(-most, most))
}

/// The least of values noted over the last [`DRIFT_WINDOW`]: one per [`DRIFT_BUCKET`],
/// so it stays small however many packets a stream sends.
#[derive(Default)]
struct Earliest {
    /// (when its stretch began, the least noted in it), oldest first; 100 ns units.
    buckets: std::collections::VecDeque<(i64, i64)>,
}

impl Earliest {
    /// The most stretches kept, should the time noted go back.
    const MAX: usize = (DRIFT_WINDOW / DRIFT_BUCKET) as usize + 2;

    /// `value` noted at `at`.
    fn note(&mut self, at: i64, value: i64) {
        match self.buckets.back_mut() {
            Some((start, least)) if at >= *start && at - *start < DRIFT_BUCKET => {
                *least = (*least).min(value);
            }
            _ => self.buckets.push_back((at, value)),
        }
        while self
            .buckets
            .front()
            .is_some_and(|&(start, _)| at.saturating_sub(start) >= DRIFT_WINDOW)
            || self.buckets.len() > Self::MAX
        {
            self.buckets.pop_front();
        }
    }

    /// The least noted over the window; `None` before anything was.
    fn least(&self) -> Option<i64> {
        self.buckets.iter().map(|&(_, v)| v).min()
    }
}

#[cfg(test)]
mod tests;
