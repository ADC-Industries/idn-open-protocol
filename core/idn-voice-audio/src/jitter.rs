//! What every buffer of a talker's numbered packets shares: the packets' count
//! ([`SeqExtend`]), what became of them ([`Counters`]), and how long a talk's gaps, pauses
//! and backlogs may be. How a talker is received and played with them is
//! `timed` (VOICE-CLIENT.md §7, idn-voice.md §V.13.5).

/// Quiet this long is the end of a talk, not a stall, ms.
pub const IDLE_MS: u32 = 1_000;
/// A frame's length until the stream's packets say otherwise: 20 ms at 48 kHz.
pub const DEFAULT_UNIT: u32 = 960;

/// A handset's sound waits this much at most, ms (60 s: a resume's backlog is the site's
/// `store_forward_s`, 30 s by default, at most 300).
pub const HANDSET_MAX_WAIT_MS: u32 = 60_000;
/// A desk input's sound waits this much at most, ms (a live input: no backlog is replayed).
pub const DESK_MAX_WAIT_MS: u32 = 2_000;
/// A gap is concealed this long (Opus's loss concealment, or FEC) before the talker goes
/// quiet, ms: three 20 ms frames, as the desk's own talkback did.
pub const CONCEAL_MS: u32 = 60;

/// A u32 sequence number as a 64-bit count, the nearest to a reference (serial numbers:
/// within 2³¹ either way). Shared by every buffer that orders numbered frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeqExtend;

impl SeqExtend {
    /// `seq` extended next to `reference` (the frame expected next, or the newest taken);
    /// with none, far from 0, so a count before it never goes below.
    pub fn extend(seq: u32, reference: Option<u64>) -> u64 {
        match reference {
            None => (1u64 << 32) + u64::from(seq),
            Some(r) => {
                let d = seq.wrapping_sub(r as u32) as i32;
                (r as i64 + i64::from(d)) as u64
            }
        }
    }
}

/// Counters since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub packets: u64,
    pub duplicates: u64,
    pub late: u64,
    pub lost: u64,
    pub stalls: u64,
    pub dropped: u64,
}

impl Counters {
    /// `o` added in (a stream let go, kept in a total).
    pub fn add(&mut self, o: &Counters) {
        self.packets += o.packets;
        self.duplicates += o.duplicates;
        self.late += o.late;
        self.lost += o.lost;
        self.stalls += o.stalls;
        self.dropped += o.dropped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_extended_to_the_nearest_count() {
        assert_eq!(SeqExtend::extend(7, None), (1 << 32) + 7);
        // Past the wrap, and back over it.
        assert_eq!(
            SeqExtend::extend(5, Some((1 << 32) + u64::from(u32::MAX))),
            (2 << 32) + 5
        );
        assert_eq!(SeqExtend::extend(u32::MAX, Some(2 << 32)), (2 << 32) - 1);
    }
}
