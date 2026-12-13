//! One talker's jitter buffer (VOICE-CLIENT.md §7, idn-voice.md §V.13.5): packets kept by
//! `seq` until their turn, one taken a pull. Its clock is the frames it gives (each the
//! stream's packet length: 20 ms, or 10 ms from a low-latency site; [`Jitter::set_unit`]),
//! so it follows whoever pulls (a phone's sound output, a desk input's clock) and needs no
//! timer. Its settings and limits are times, turned into frames of the stream's length
//! (rounded up).
//!
//! - **Start**: playing begins once the frames waiting reach the target (the channel's
//!   `jitter_start_ms`), or once the first has waited that long (a talk shorter than the
//!   target is still heard), or at once with a backlog (a resume's: played straight away).
//! - **A gap, later frames here**: as its [`Policy::gap`] says. [`Gap::Jump`] (a reliable
//!   link, where a missing frame never comes: the server dropped it for a slow link): play
//!   jumps to the next frame here, concealing once with that frame's FEC. [`Gap::Conceal`]
//!   (a live desk input): each missing frame is concealed in its turn (FEC from the next
//!   packet when it is the next) up to the policy's time, then play jumps. The frames
//!   skipped are counted lost.
//! - **Nothing here (an underrun)**: late, not lost: concealed without moving on, so the
//!   buffer holds that much more once the frames come. That is a stall: the target grows
//!   by the wait (at most [`GROW_MAX_MS`] a stall), up to `jitter_max_ms`; play goes on
//!   from the first frame that came. Nothing for [`IDLE_MS`] is a talk that ended: quiet,
//!   the target halfway back to the start, and a fresh start later.
//! - **Steady**: the target shrinks a frame every [`Policy::shrink_every_ms`] played
//!   without a stall, not below the start. Frames beyond the target are caught up by the
//!   player ([`Jitter::excess`]).
//! - Duplicates (a resume's `have` was older than what arrived) and frames after their
//!   turn are dropped, counted. Beyond [`Policy::max_wait_ms`] waiting the oldest go.
//! - **Numbers starting again** (a new talk or replay counting from 0 on the same stream):
//!   a frame before the next one's turn while nothing waits and the stream is quiet, after
//!   a replay's end ([`Jitter::end`]), or more than `max_wait_ms` of frames before it,
//!   starts the stream afresh.
//!
//! `seq` is the talker's u32 count, compared as serial numbers (it may wrap): kept as a
//! 64-bit count extended from the frame expected next ([`SeqExtend`]).

use crate::{SAMPLES_PER_MS, frames};
use std::collections::BTreeMap;

/// Quiet this long after an underrun is the end of a talk, not a stall, ms.
pub const IDLE_MS: u32 = 1_000;
/// What one stall grows the target by at most, ms. (A talk that ends and another that
/// starts within a second reads as a stall; this bounds what that costs.)
pub const GROW_MAX_MS: u32 = 100;
/// A frame's length until the stream's packets say otherwise: 20 ms at 48 kHz.
pub const DEFAULT_UNIT: u32 = 960;

/// A handset's buffer holds this at most, ms (60 s: a resume's backlog is the site's
/// `store_forward_s`, 30 s by default, at most 300).
pub const HANDSET_MAX_WAIT_MS: u32 = 60_000;
/// A handset's target shrinks a frame per this much played without a stall, ms.
pub const HANDSET_SHRINK_EVERY_MS: u32 = 5_000;
/// A desk input's buffer holds this at most, ms (a live input: no backlog is replayed).
pub const DESK_MAX_WAIT_MS: u32 = 2_000;
/// A desk input's target shrinks a frame per this much played without a stall, ms.
pub const DESK_SHRINK_EVERY_MS: u32 = 3_000;
/// A desk input conceals a gap or an underrun this long (Opus's loss concealment, or FEC)
/// before the talker goes quiet, ms: three 20 ms frames, as the desk's own talkback did.
pub const DESK_CONCEAL_MS: u32 = 60;

/// How a gap (a frame missing while later ones wait) is played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// Jumped at once, concealed once with the next frame's FEC: a reliable link, where a
    /// missing frame never comes. What waits beyond the target counts the frames queued.
    Jump,
    /// Each missing frame concealed in its turn, up to `max_ms`, then jumped: a live
    /// input, where a gap is time to fill. What waits beyond the target counts the span
    /// from the next frame to the newest (a gap in it is time to play too).
    Conceal { max_ms: u32 },
}

/// A buffer's rules beside the channel's start and maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Sound waiting at most, ms: past it the oldest go.
    pub max_wait_ms: u32,
    /// Played without a stall per frame the target shrinks, ms.
    pub shrink_every_ms: u32,
    pub gap: Gap,
}

impl Policy {
    /// A handset (idn-voice-client): a reliable link with store-and-forward; a resume's
    /// backlog is kept and played.
    pub const HANDSET: Policy = Policy {
        max_wait_ms: HANDSET_MAX_WAIT_MS,
        shrink_every_ms: HANDSET_SHRINK_EVERY_MS,
        gap: Gap::Jump,
    };
    /// A live desk input (`voice-out`): late sound is worse than a gap.
    pub const DESK: Policy = Policy {
        max_wait_ms: DESK_MAX_WAIT_MS,
        shrink_every_ms: DESK_SHRINK_EVERY_MS,
        gap: Gap::Conceal {
            max_ms: DESK_CONCEAL_MS,
        },
    };
}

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

/// What to play next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pop {
    /// Nothing (not started, or the talk ended).
    Silence,
    /// This packet.
    Play(Vec<u8>),
    /// A frame lost: concealed (with the packet after it's FEC when it is given: the one
    /// played next).
    Lost(Option<Vec<u8>>),
    /// Nothing yet: concealed while the player allows, play waits (the `n`th frame of
    /// this wait).
    Stall(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    /// Frames came; pulls since the first.
    Priming(u32),
    Playing,
    /// An underrun; pulls since.
    Stalled(u32),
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

#[derive(Debug)]
pub struct Jitter {
    policy: Policy,
    /// By extended `seq`.
    q: BTreeMap<u64, Vec<u8>>,
    /// The next to play (once started), and the newest taken in (for extending).
    next: Option<u64>,
    last: Option<u64>,
    state: State,
    /// Frames.
    target: u32,
    start: u32,
    max: u32,
    steady: u32,
    /// Frames of a gap concealed so far ([`Gap::Conceal`]).
    gap_run: u32,
    /// The settings, ms, and a frame's length, samples at 48 kHz.
    start_ms: u32,
    max_ms: u32,
    unit: u32,
    /// A replay ended: the next frame may start the numbers again.
    ended: bool,
    pub counters: Counters,
}

impl Jitter {
    /// Starting at `start_ms`, growing to `max_ms` at most, by `policy`; frames of 20 ms
    /// until [`Jitter::set_unit`].
    pub fn new(start_ms: u32, max_ms: u32, policy: Policy) -> Jitter {
        let unit = DEFAULT_UNIT;
        let start = frames(start_ms, unit);
        Jitter {
            policy,
            q: BTreeMap::new(),
            next: None,
            last: None,
            state: State::Idle,
            target: start,
            start,
            max: frames(max_ms, unit).max(start),
            steady: 0,
            gap_run: 0,
            start_ms,
            max_ms,
            unit,
            ended: false,
            counters: Counters::default(),
        }
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// `ms` as frames of this stream's length.
    pub fn count(&self, ms: u32) -> u32 {
        frames(ms, self.unit)
    }

    /// New settings (a channel's changed); the target kept within them.
    pub fn set_limits(&mut self, start_ms: u32, max_ms: u32) {
        self.start_ms = start_ms;
        self.max_ms = max_ms;
        self.start = self.count(start_ms);
        self.max = self.count(max_ms).max(self.start);
        self.target = self.target.clamp(self.start, self.max);
    }

    /// The stream's packets are `samples` long (48 kHz; from the packet itself): the
    /// settings and the target, kept as times, are counted in frames of that length.
    pub fn set_unit(&mut self, samples: u32) {
        if samples == 0 || samples == self.unit {
            return;
        }
        let target_ms = self.target * self.unit / SAMPLES_PER_MS;
        self.unit = samples;
        self.start = self.count(self.start_ms);
        self.max = self.count(self.max_ms).max(self.start);
        self.target = self.count(target_ms).clamp(self.start, self.max);
        self.steady = 0;
    }

    /// A frame's length, samples at 48 kHz.
    pub fn unit(&self) -> u32 {
        self.unit
    }

    /// Frames waiting at most (the policy's `max_wait_ms` of them).
    pub fn max_frames(&self) -> usize {
        self.count(self.policy.max_wait_ms) as usize
    }

    fn extend(&self, seq: u32) -> u64 {
        SeqExtend::extend(seq, self.next.or(self.last))
    }

    /// The stream afresh: a new count (a new talk, a replay again).
    fn reset(&mut self) {
        self.q.clear();
        self.next = None;
        self.last = None;
        self.state = State::Idle;
        self.gap_run = 0;
        self.ended = false;
    }

    /// A replay's last frame came: the next one may count from 0 again.
    pub fn end(&mut self) {
        self.ended = true;
    }

    /// A packet came.
    pub fn push(&mut self, seq: u32, packet: Vec<u8>) {
        if self.ended && self.q.is_empty() {
            self.reset();
        }
        let mut s = self.extend(seq);
        if let Some(n) = self.next
            && s < n
        {
            let quiet = self.q.is_empty() && matches!(self.state, State::Idle | State::Stalled(_));
            if quiet || n - s > self.max_frames() as u64 {
                // Numbers starting again: a fresh stream.
                self.reset();
                s = self.extend(seq);
            } else {
                self.counters.late += 1;
                return;
            }
        }
        if self.q.contains_key(&s) {
            self.counters.duplicates += 1;
            return;
        }
        self.counters.packets += 1;
        self.q.insert(s, packet);
        self.last = Some(self.last.map_or(s, |l| l.max(s)));
        let most = self.max_frames();
        while self.q.len() > most {
            if let Some((k, _)) = self.q.pop_first() {
                self.counters.dropped += 1;
                if self.next.is_some_and(|n| n <= k) {
                    self.next = Some(k + 1);
                }
            }
        }
        if self.state == State::Idle {
            self.state = State::Priming(0);
        }
    }

    /// The next frame's turn.
    pub fn pop(&mut self) -> Pop {
        match self.state {
            State::Idle => Pop::Silence,
            State::Priming(waited) => {
                let waited = waited + 1;
                if self.q.len() as u32 >= self.target || waited >= self.target {
                    self.next = self.q.keys().next().copied();
                    self.state = State::Playing;
                    self.play()
                } else {
                    self.state = State::Priming(waited);
                    Pop::Silence
                }
            }
            State::Playing => self.play(),
            State::Stalled(waited) => {
                let Some(&first) = self.q.keys().next() else {
                    let waited = waited + 1;
                    if waited > self.count(IDLE_MS) {
                        // The talk ended: quiet, the target halfway back to its start.
                        self.state = State::Idle;
                        self.next = None;
                        // The newest too: a next talk counting from 0 must not be measured
                        // against the old count (bug run 2026-12).
                        self.last = None;
                        self.target = self.start + (self.target - self.start) / 2;
                        return Pop::Silence;
                    }
                    self.state = State::Stalled(waited);
                    return Pop::Stall(waited);
                };
                // Frames again within the second: a stall. Play on from the first that
                // came (any before it never will), keeping more.
                self.counters.stalls += 1;
                let grow = waited.min(self.count(GROW_MAX_MS));
                self.target = (self.target + grow).min(self.max);
                self.steady = 0;
                if let Some(n) = self.next
                    && first > n
                {
                    self.counters.lost += first - n;
                }
                self.next = Some(first);
                self.gap_run = 0;
                self.state = State::Playing;
                self.play()
            }
        }
    }

    fn play(&mut self) -> Pop {
        let Some(n) = self.next else {
            self.state = State::Idle;
            return Pop::Silence;
        };
        if let Some(p) = self.q.remove(&n) {
            self.next = Some(n + 1);
            self.gap_run = 0;
            self.steady += 1;
            if self.steady >= self.count(self.policy.shrink_every_ms) {
                self.steady = 0;
                self.target = self.target.saturating_sub(1).max(self.start);
            }
            return Pop::Play(p);
        }
        if let Some(&k) = self.q.keys().next() {
            // A gap (none before n waits: those went late).
            let jump = match self.policy.gap {
                Gap::Jump => true,
                // Frame n concealed in its turn; the last one concealed, or the one
                // before k, with k's FEC, and play on at k.
                Gap::Conceal { max_ms } => {
                    self.gap_run += 1;
                    k == n + 1 || self.gap_run >= self.count(max_ms)
                }
            };
            if jump {
                self.counters.lost += k - n;
                self.next = Some(k);
                self.gap_run = 0;
                return Pop::Lost(self.q.get(&k).cloned());
            }
            self.counters.lost += 1;
            self.next = Some(n + 1);
            return Pop::Lost(None);
        }
        self.state = State::Stalled(1);
        Pop::Stall(1)
    }

    /// Frames waiting beyond the target (to catch up on): those queued ([`Gap::Jump`]), or
    /// the span from the next to the newest while playing ([`Gap::Conceal`]: a gap in it
    /// is time to play too).
    pub fn excess(&self) -> u32 {
        let waiting = match (self.policy.gap, self.next, self.last) {
            (Gap::Conceal { .. }, Some(n), Some(l)) if l >= n && self.state == State::Playing => {
                (l - n + 1).min(u64::from(u32::MAX)) as u32
            }
            _ => self.q.len() as u32,
        };
        waiting.saturating_sub(self.target)
    }

    /// Frames waiting.
    pub fn waiting(&self) -> u32 {
        self.q.len() as u32
    }

    /// The target, frames.
    pub fn target(&self) -> u32 {
        self.target
    }

    /// What waits, ms.
    pub fn waiting_ms(&self) -> u32 {
        self.waiting() * self.unit / SAMPLES_PER_MS
    }

    /// The target, ms.
    pub fn target_ms(&self) -> u32 {
        self.target * self.unit / SAMPLES_PER_MS
    }

    /// What waits beyond the target, ms.
    pub fn excess_ms(&self) -> u32 {
        self.excess() * self.unit / SAMPLES_PER_MS
    }

    /// Nothing waiting and not playing.
    pub fn idle(&self) -> bool {
        self.state == State::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(seq: u32) -> Vec<u8> {
        seq.to_le_bytes().to_vec()
    }

    fn seq_of(p: &Pop) -> Option<u32> {
        match p {
            Pop::Play(b) => Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            _ => None,
        }
    }

    fn handset(start_ms: u32, max_ms: u32) -> Jitter {
        Jitter::new(start_ms, max_ms, Policy::HANDSET)
    }

    fn desk(start_ms: u32, max_ms: u32) -> Jitter {
        Jitter::new(start_ms, max_ms, Policy::DESK)
    }

    #[test]
    fn it_starts_at_its_target_and_plays_in_order_whatever_the_arrival_order() {
        let mut j = handset(100, 2000);
        assert_eq!(j.target(), 5);
        for s in [12, 10, 11, 14, 13] {
            j.push(s, pkt(s));
        }
        let got: Vec<_> = (0..5).map(|_| seq_of(&j.pop())).collect();
        assert_eq!(got, [Some(10), Some(11), Some(12), Some(13), Some(14)]);
        // A frame after its turn is dropped, as is one again.
        j.push(11, pkt(11));
        j.push(16, pkt(16));
        j.push(16, pkt(16));
        assert_eq!((j.counters.late, j.counters.duplicates), (1, 1));
        // The same for the desk's policy, below the start waiting.
        let mut j = desk(60, 300);
        assert_eq!(j.target(), 3);
        j.push(12, pkt(12));
        assert_eq!(j.pop(), Pop::Silence, "below the start: waits");
        j.push(10, pkt(10));
        j.push(11, pkt(11));
        let got: Vec<_> = (0..3).map(|_| seq_of(&j.pop())).collect();
        assert_eq!(got, [Some(10), Some(11), Some(12)]);
        j.push(14, pkt(14));
        j.push(13, pkt(13));
        j.push(11, pkt(11));
        j.push(14, pkt(14));
        assert_eq!((j.counters.late, j.counters.duplicates), (1, 1));
        assert_eq!(seq_of(&j.pop()), Some(13));
        assert_eq!(seq_of(&j.pop()), Some(14));
    }

    #[test]
    fn a_short_talk_is_played_after_the_target_s_time() {
        let mut j = handset(200, 2000);
        j.push(1, pkt(1));
        j.push(2, pkt(2));
        for _ in 0..9 {
            assert_eq!(j.pop(), Pop::Silence);
        }
        assert_eq!(seq_of(&j.pop()), Some(1));
        assert_eq!(seq_of(&j.pop()), Some(2));
    }

    /// [`Gap::Jump`]: a gap is jumped once with the next frame's FEC.
    #[test]
    fn a_gap_is_jumped_once_with_the_next_frame_s_fec() {
        let mut j = handset(60, 2000);
        for s in [1, 2, 4, 5] {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(1));
        assert_eq!(seq_of(&j.pop()), Some(2));
        assert_eq!(j.pop(), Pop::Lost(Some(pkt(4))));
        assert_eq!(seq_of(&j.pop()), Some(4));
        // Two missing: one concealment, not two (they never come over a reliable link).
        j.push(8, pkt(8));
        assert_eq!(seq_of(&j.pop()), Some(5));
        assert_eq!(j.pop(), Pop::Lost(Some(pkt(8))));
        assert_eq!(seq_of(&j.pop()), Some(8));
        assert_eq!(j.counters.lost, 3);
        assert_eq!(j.target(), 3, "losses don't grow it");
    }

    /// [`Gap::Conceal`]: a lost frame is concealed in its turn with the next packet's
    /// FEC; a long gap is concealed for its time (three 20 ms frames), then play goes on
    /// at the next frame here; a frame that comes after its turn was concealed is dropped
    /// as late.
    #[test]
    fn the_desk_conceals_losses_in_their_turn() {
        let mut j = desk(40, 300);
        for s in [1, 2, 4, 5] {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(1));
        assert_eq!(seq_of(&j.pop()), Some(2));
        assert_eq!(j.pop(), Pop::Lost(Some(pkt(4))));
        j.push(3, pkt(3));
        assert_eq!(j.counters.late, 1);
        assert_eq!(seq_of(&j.pop()), Some(4));
        assert_eq!(seq_of(&j.pop()), Some(5));
        j.push(20, pkt(20));
        assert_eq!(j.count(DESK_CONCEAL_MS), 3);
        // The span to 20 counts as waiting: a gap is time to play.
        assert_eq!(j.excess(), 15 - 2);
        assert_eq!(j.pop(), Pop::Lost(None));
        assert_eq!(j.pop(), Pop::Lost(None));
        assert_eq!(j.pop(), Pop::Lost(Some(pkt(20))));
        assert_eq!(seq_of(&j.pop()), Some(20));
        assert_eq!(j.counters.lost, 1 + 14);
        assert_eq!(j.target(), 2, "losses don't grow it");
    }

    #[test]
    fn a_stall_waits_without_moving_on_and_grows_the_target() {
        let mut j = handset(60, 200);
        for s in 0..3 {
            j.push(s, pkt(s));
        }
        for s in 0..3 {
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        // The link stalls 4 frames; then everything it held comes at once.
        for n in 1..=4 {
            assert_eq!(j.pop(), Pop::Stall(n));
        }
        for s in 3..9 {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(3), "nothing skipped");
        assert_eq!(j.counters.stalls, 1);
        assert_eq!(j.target(), 3 + 4);
        // Another long stall: grown by GROW_MAX_MS at most, and never past the maximum.
        for s in 4..9 {
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        for _ in 0..20 {
            j.pop();
        }
        j.push(9, pkt(9));
        assert_eq!(seq_of(&j.pop()), Some(9));
        assert_eq!(j.target(), 10, "200 ms at most");
        // Out of a stall with a gap: from the first frame that came.
        j.pop();
        j.push(12, pkt(12));
        assert_eq!(seq_of(&j.pop()), Some(12));
        assert_eq!(j.counters.lost, 2);
    }

    /// The desk's underrun: the frames that come late play from where it stopped, the
    /// target grows by the wait, and steady play brings it back down (sooner than a
    /// handset's).
    #[test]
    fn the_desk_s_underrun_grows_the_target_and_shrinks_back() {
        let mut j = desk(40, 300);
        for s in 0..2 {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(0));
        assert_eq!(seq_of(&j.pop()), Some(1));
        for n in 1..=4 {
            assert_eq!(j.pop(), Pop::Stall(n));
        }
        for s in 2..8 {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(2), "nothing skipped");
        assert_eq!(j.counters.stalls, 1);
        assert_eq!(j.target(), 2 + 4);
        for s in 8..2_008 {
            j.push(s, pkt(s));
            assert!(seq_of(&j.pop()).is_some());
        }
        assert_eq!(j.target(), 2);
    }

    #[test]
    fn a_talk_that_ended_starts_afresh_and_steady_play_shrinks_the_target() {
        let mut j = handset(40, 2000);
        j.push(1, pkt(1));
        j.push(2, pkt(2));
        j.pop();
        j.pop();
        for _ in 0..=50 {
            j.pop();
        }
        assert!(j.idle());
        assert_eq!(j.counters.stalls, 0);
        // The next talk: primed again from its own first frame.
        j.push(100, pkt(100));
        assert_eq!(j.pop(), Pop::Silence);
        assert_eq!(seq_of(&j.pop()), Some(100));
        // Grown by a stall, then steady for a while: back down, not below the start.
        let mut j = handset(40, 2000);
        j.push(0, pkt(0));
        j.push(1, pkt(1));
        j.pop();
        j.pop();
        j.pop();
        j.pop();
        j.pop();
        let mut s = 2;
        j.push(s, pkt(s));
        j.pop();
        assert_eq!(j.target(), 2 + 3);
        for _ in 0..250 * 5 {
            s += 1;
            j.push(s, pkt(s));
            assert!(seq_of(&j.pop()).is_some());
        }
        assert_eq!(j.target(), 2);
        // Grown again, then the talk ends: halfway back.
        let mut j = handset(40, 2000);
        j.push(0, pkt(0));
        j.pop();
        j.pop();
        for _ in 0..5 {
            j.pop();
        }
        j.push(1, pkt(1));
        j.pop();
        assert_eq!(j.target(), 2 + 5);
        for _ in 0..=50 + 1 {
            j.pop();
        }
        assert!(j.idle());
        assert_eq!(j.target(), 2 + 2);
    }

    #[test]
    fn a_backlog_plays_at_once_and_is_bounded() {
        let mut j = handset(200, 2000);
        for s in 0..1500 {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(0));
        assert_eq!(j.excess(), 1499 - 10);
        let most = j.max_frames() as u32;
        assert_eq!(most, 3_000);
        for s in 1500..(most + 1600) {
            j.push(s, pkt(s));
        }
        assert_eq!(j.waiting(), most);
        assert!(j.counters.dropped > 0);
        // Play went on from the oldest kept.
        let first = seq_of(&j.pop()).unwrap();
        assert_eq!(first, 1600);
        // The desk keeps 2 s at most.
        assert_eq!(desk(40, 300).max_frames(), 100);
    }

    #[test]
    fn ten_ms_frames_keep_the_same_times() {
        let mut j = handset(100, 2000);
        assert_eq!(j.target(), 5);
        j.set_unit(480);
        assert_eq!((j.target(), j.target_ms()), (10, 100));
        assert_eq!(j.max_frames(), 6_000);
        for s in 0..12 {
            j.push(s, pkt(s));
        }
        assert_eq!(j.waiting_ms(), 120);
        assert_eq!(seq_of(&j.pop()), Some(0));
        assert_eq!(j.excess_ms(), 10);
        // A stall of 15 frames (150 ms) grows it by 100 ms at most: 10 frames.
        for _ in 1..12 {
            j.pop();
        }
        for _ in 0..15 {
            j.pop();
        }
        j.push(12, pkt(12));
        assert_eq!(seq_of(&j.pop()), Some(12));
        assert_eq!(j.target_ms(), 200);
        // A low-latency start: 20 ms is two frames.
        let mut j = handset(20, 2000);
        j.set_unit(480);
        j.push(0, pkt(0));
        assert_eq!(j.pop(), Pop::Silence);
        assert_eq!(seq_of(&j.pop()), Some(0));
        // A time that isn't whole frames is rounded up: never less than asked.
        assert_eq!(handset(30, 2000).target(), 2);
    }

    #[test]
    fn numbers_that_wrap_play_in_order() {
        let mut j = handset(60, 2000);
        for s in [u32::MAX - 1, u32::MAX, 0, 1] {
            j.push(s, pkt(s));
        }
        let got: Vec<_> = (0..4).map(|_| seq_of(&j.pop())).collect();
        assert_eq!(got, [Some(u32::MAX - 1), Some(u32::MAX), Some(0), Some(1)]);
        assert_eq!(j.counters.late, 0);
        assert_eq!(
            SeqExtend::extend(5, Some((1 << 32) + u64::from(u32::MAX))),
            (2 << 32) + 5
        );
        assert_eq!(SeqExtend::extend(u32::MAX, Some(2 << 32)), (2 << 32) - 1);
    }

    #[test]
    fn a_replay_counting_from_zero_again_is_played() {
        let mut j = handset(20, 2000);
        for s in 0..5 {
            j.push(s, pkt(s));
        }
        for s in 0..5 {
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        // The replay ends; the next one counts from 0 on the same stream.
        j.end();
        j.pop();
        j.push(0, pkt(0));
        j.push(1, pkt(1));
        assert_eq!(seq_of(&j.pop()), Some(0));
        assert_eq!(seq_of(&j.pop()), Some(1));
        assert_eq!(j.counters.late, 0);
        // Without the end, a stream gone quiet takes a count started again too.
        for _ in 0..3 {
            j.pop();
        }
        j.push(0, pkt(0));
        assert_eq!(seq_of(&j.pop()), Some(0));
        // The desk's new talk counting from 0 again after the last one ended plays.
        let mut j = desk(20, 300);
        for s in 0..5 {
            j.push(s, pkt(s));
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        j.pop();
        j.push(0, pkt(0));
        assert_eq!(seq_of(&j.pop()), Some(0));
        assert_eq!(j.counters.late, 0);
    }

    #[test]
    fn a_desk_talk_counting_from_zero_after_quiet_has_no_stale_excess() {
        let mut j = desk(20, 300);
        for s in 0..1000 {
            j.push(s, pkt(s));
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        // Quiet beyond IDLE_MS: the talk ended.
        for _ in 0..=j.count(IDLE_MS) + 1 {
            j.pop();
        }
        assert!(j.idle());
        // The next talk counts from 0: only its own frames wait.
        for s in 0..3 {
            j.push(s, pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(0));
        assert!(j.excess() <= 2, "excess {}", j.excess());
        assert_eq!(seq_of(&j.pop()), Some(1));
        assert_eq!(seq_of(&j.pop()), Some(2));
    }
}
