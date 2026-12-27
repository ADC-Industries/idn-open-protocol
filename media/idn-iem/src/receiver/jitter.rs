//! The jitter buffer (idn-iem.md §I.8.2): frames kept by seq until their turn, played one
//! a pull. Its clock is the frames it plays (5 ms each), so it follows the phone's sound
//! output and needs no timer of its own.
//!
//! - **Start:** playing begins once the frames waiting reach the target (`start_ms`,
//!   ~15 ms).
//! - **Missing frame, later ones here:** lost; concealed, and play moves on.
//! - **Nothing here yet (an underrun):** the frame is late, not lost: a concealed frame is
//!   played *without* moving on, so the buffer grows by a frame, and the target's margin
//!   by one too (up to `max_ms`). After 200 ms of nothing the flow has stopped: silence,
//!   and a fresh start when frames come again.
//! - **Frames lost while nothing was here:** concealed already, one for one, by the frames
//!   played waiting: when sound comes again, play moves past as many as it waited, as long
//!   as the target stays buffered, and conceals only the rest.
//! - **Too much buffered:** when, over a whole second, a frame more than the target was
//!   always waiting, one frame is taken out (two played as one, crossfaded): this follows
//!   the desk's clock drifting from the phone's. Three frames or more over it for 200 ms
//!   (what a burst added): one out every 200 ms. A margin unused for 10 s shrinks by
//!   1 ms (not below `min_ms`). Far too much (past `max_ms`) jumps back to the target at
//!   once, as does the start: playing begins with the newest frames.
//! - Sequence numbers are extended to 64 bits as IDN Voice's are
//!   (`idn_voice_audio::jitter::SeqExtend`); the rest is this buffer's own (see
//!   `Jitter` for why it isn't the shared one).
//! - Frames again (a duplicate, the same packet by unicast and multicast) and frames
//!   after their turn (late) are dropped and counted.

use crate::wire::Audio;
use idn_voice_audio::jitter::SeqExtend;
use std::collections::BTreeMap;

/// One frame's channels, as far as they came.
#[derive(Debug, Clone, Default)]
pub(crate) struct Frame {
    /// Its sequence number (read by the tests only: the order frames come out in).
    #[cfg_attr(not(test), allow(dead_code))]
    pub seq: u32,
    /// When its first sample was taken at the desk (ns), and the AUDIO flags.
    pub time: u64,
    pub flags: u8,
    pub samples: usize,
    pub entries: Vec<(u16, Vec<u8>)>,
    /// The packets it came in, and those seen (a bit each, parts 0–63).
    parts: u8,
    seen: u64,
}

impl Frame {
    /// The share of its packets that never came (0 to 1).
    fn missing(&self) -> f32 {
        let parts = u32::from(self.parts.clamp(1, 64));
        1.0 - (self.seen.count_ones().min(parts) as f32 / parts as f32)
    }
}

/// An AUDIO packet made ready for the buffer before its lock is taken: its Opus frames
/// moved out of the packet, so nothing is copied while the buffer is held (the audio
/// thread takes the same lock for every frame it plays).
#[derive(Debug, Clone)]
pub(crate) struct Part {
    pub seq: u32,
    pub time: u64,
    pub flags: u8,
    pub frame_samples: u16,
    pub part: u8,
    pub parts: u8,
    pub entries: Vec<(u16, Vec<u8>)>,
}

impl From<Audio> for Part {
    fn from(a: Audio) -> Part {
        Part {
            seq: a.seq,
            time: a.time,
            flags: a.flags,
            frame_samples: a.frame_samples,
            part: a.part,
            parts: a.parts,
            entries: a.entries.into_iter().map(|x| (x.id, x.data)).collect(),
        }
    }
}

/// What to play next.
#[derive(Debug)]
pub(crate) enum Pop {
    /// Nothing (not started, or the flow stopped).
    Silence,
    Play(Frame),
    /// A frame lost: concealed, play moved on.
    Lost,
    /// No frame yet: concealed, play waits (the buffer grows a frame).
    Stall,
    /// Two frames as one, the first crossfaded into the second (the buffer shrinks one).
    Splice(Frame, Frame),
}

/// Counters since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// AUDIO packets taken into the buffer.
    pub packets: u64,
    /// Packets dropped as seen before.
    pub duplicates: u64,
    /// Packets that came after their frame's turn.
    pub late: u64,
    /// Frames that never came (later ones there): concealed at their turn, or already by the
    /// wait before (an underrun).
    pub lost: u64,
    /// Frames played concealed (lost and underruns).
    pub concealed: u64,
    /// Times nothing was there at a frame's turn.
    pub underruns: u64,
    /// Frames taken out to shrink the buffer (crossfaded).
    pub drops: u64,
    /// Frames jumped over (far too much buffered, or a fresh start).
    pub skips: u64,
    /// Fresh starts (the flow stopped and came back, or jumped).
    pub restarts: u64,
    /// Frames played concealed because the buffer was held by another thread at their turn
    /// (the audio thread never waits for it).
    pub held: u64,
}

/// After this long with nothing to play, the flow has stopped.
const STOPPED_MS: f32 = 200.0;
/// The window over which the least waiting is looked at (frames: 1 s at 5 ms).
const WINDOW: u32 = 200;
/// Frames without an underrun before the margin shrinks by 1 ms (10 s).
const CALM: u32 = 2000;
/// Frames kept at most (5 s).
const MAX_SLOTS: usize = 1000;
/// Frames played that wait to be freed at most: a list with this room, never grown (it is
/// filled on the audio thread). A packet comes about as often as a frame is played, and
/// takes them all.
pub(crate) const SPENT_ROOM: usize = 32;

/// The musicians' buffer. Not `idn_voice_audio::Jitter`: that one holds whole Opus
/// packets of one size and adapts in whole frames with integer settings; this one gathers
/// frames sent in several packets (parts, with a loss share each), adapts its margin by
/// 1 ms within `min_ms`..`max_ms`, takes frames out by the least waiting over a window,
/// and passes over old frames at a start: the 5 ms policy above, which the shared buffer
/// would need its own mode for.
pub(crate) struct Jitter {
    frame_ms: f32,
    min_ms: f32,
    max_ms: f32,
    /// What the buffer keeps beyond the frame playing (the target is a frame and this).
    margin_ms: f32,
    slots: BTreeMap<u64, Frame>,
    /// Frames played or passed over, for the thread that puts packets in to free.
    spent: Vec<Frame>,
    /// The newest seq seen, unwrapped (from 2^32 so earlier ones stay positive).
    last_ext: Option<u64>,
    newest: Option<u64>,
    play: Option<u64>,
    stalls: u32,
    window: u32,
    window_min: f32,
    calm: u32,
    level_ema: f32,
    loss_ema: f32,
    pub counters: Counters,
}

impl Jitter {
    /// `start_ms` to start with (and the target), adapting within `min_ms`..`max_ms`;
    /// `max_ms` at most what it keeps (`MAX_SLOTS` frames): a target past that would
    /// never start.
    pub fn new(frame_ms: f32, start_ms: f32, min_ms: f32, max_ms: f32) -> Jitter {
        let max_ms = max_ms.min(MAX_SLOTS as f32 * frame_ms).max(frame_ms * 2.0);
        let min_ms = min_ms.clamp(frame_ms, max_ms);
        let start = start_ms.clamp(min_ms, max_ms);
        Jitter {
            frame_ms,
            min_ms,
            max_ms,
            margin_ms: start - frame_ms,
            slots: BTreeMap::new(),
            spent: Vec::with_capacity(SPENT_ROOM),
            last_ext: None,
            newest: None,
            play: None,
            stalls: 0,
            window: 0,
            window_min: f32::MAX,
            calm: 0,
            level_ema: 0.0,
            loss_ema: 0.0,
            counters: Counters::default(),
        }
    }

    /// What it holds on average (ms ahead of the frame playing, the frame included).
    pub fn level_ms(&self) -> f32 {
        if self.play.is_some() {
            self.level_ema
        } else {
            0.0
        }
    }

    /// What it aims to keep (ms).
    pub fn target_ms(&self) -> f32 {
        self.frame_ms + self.margin_ms
    }

    /// The target in whole frames (at least 1).
    fn target_frames(&self) -> u64 {
        ((self.target_ms() - 0.01) / self.frame_ms).ceil().max(1.0) as u64
    }

    /// The share of packets lost lately (0 to 1; about the last second).
    pub fn loss(&self) -> f32 {
        self.loss_ema
    }

    #[cfg(test)]
    pub fn playing(&self) -> bool {
        self.play.is_some()
    }

    /// Forgets everything (a new flow): starts afresh.
    pub fn reset(&mut self) {
        self.slots.clear();
        self.last_ext = None;
        self.newest = None;
        self.play = None;
        self.stalls = 0;
        self.window = 0;
        self.window_min = f32::MAX;
    }

    fn ext(&self, seq: u32) -> u64 {
        SeqExtend::extend(seq, self.last_ext)
    }

    /// An AUDIO packet in. A packet not kept (seen before, or late) is given back, to be
    /// let go by the caller once the buffer's lock is (no freeing under it).
    pub fn insert(&mut self, a: Part) -> Option<Part> {
        let mut e = self.ext(a.seq);
        if let Some(n) = self.newest
            && (e > n + 400 || e + 400 < n)
        {
            // A jump of seconds (the desk's flow started again): afresh.
            self.counters.restarts += 1;
            self.reset();
            e = self.ext(a.seq);
        }
        if self.play.is_some_and(|p| e < p) {
            self.counters.late += 1;
            return Some(a);
        }
        let slot = self.slots.entry(e).or_insert_with(|| Frame {
            seq: a.seq,
            time: a.time,
            flags: a.flags,
            samples: usize::from(a.frame_samples).clamp(120, crate::MAX_FRAME_SAMPLES),
            entries: Vec::new(),
            parts: a.parts,
            seen: 0,
        });
        let bit = 1u64 << (a.part % 64);
        if slot.seen & bit != 0 {
            self.counters.duplicates += 1;
            return Some(a);
        }
        slot.seen |= bit;
        if a.part == 0 {
            slot.time = a.time;
        }
        // The packet's frames moved in (its list taken whole for a frame's first packet).
        if slot.entries.is_empty() {
            slot.entries = a.entries;
        } else {
            slot.entries.extend(a.entries);
        }
        self.counters.packets += 1;
        self.last_ext = Some(self.last_ext.map_or(e, |l| l.max(e)));
        self.newest = Some(self.newest.map_or(e, |n| n.max(e)));
        while self.slots.len() > MAX_SLOTS {
            self.slots.pop_first();
        }
        None
    }

    fn note_loss(&mut self, x: f32) {
        self.loss_ema += (x - self.loss_ema) * 0.005;
    }

    /// The audio thread's frames played, moved here to be freed by the thread that puts
    /// packets in (as many as there is room for; nothing is made or freed here).
    pub fn give_back(&mut self, played: &mut Vec<Frame>) {
        while self.spent.len() < SPENT_ROOM
            && let Some(f) = played.pop()
        {
            self.spent.push(f);
        }
    }

    /// The frames given back, for `empty` (an empty list with [`SPENT_ROOM`]): the caller
    /// frees them once the buffer's lock is let go.
    pub fn swap_spent(&mut self, empty: &mut Vec<Frame>) {
        debug_assert!(empty.is_empty() && empty.capacity() >= SPENT_ROOM);
        std::mem::swap(&mut self.spent, empty);
    }

    /// Frames before `to` passed over, given back as those played (past the room for them:
    /// freed here).
    fn pass_over(&mut self, to: u64) {
        while let Some(e) = self.slots.first_entry()
            && *e.key() < to
        {
            let f = e.remove();
            if self.spent.len() < SPENT_ROOM {
                self.spent.push(f);
            }
        }
    }

    /// The next frame to play.
    pub fn pop(&mut self) -> Pop {
        let Some(n) = self.newest else {
            return Pop::Silence;
        };
        let p = match self.play {
            Some(p) => p,
            None => {
                let Some(&first) = self.slots.keys().next() else {
                    return Pop::Silence;
                };
                // The target's worth of the newest frames: older ones (waiting while
                // nothing played yet) are passed over.
                let keep = self.target_frames();
                if n - first + 1 < keep {
                    return Pop::Silence;
                }
                let start = n + 1 - keep;
                self.counters.skips += start - first;
                self.pass_over(start);
                self.play = Some(start);
                self.window = 0;
                self.window_min = f32::MAX;
                start
            }
        };
        let mut p = p;
        // Sound again after a wait, its first frames lost: the wait concealed as many
        // already. (They were concealed a second time, and the delay stayed up by the
        // length of the gap.) No further than leaves the target buffered.
        if self.stalls > 0 && n > p {
            let first = self.slots.range(p..).next().map_or(p, |(&k, _)| k);
            let skip = (first - p)
                .min(u64::from(self.stalls))
                .min((n - p + 1).saturating_sub(self.target_frames()));
            for _ in 0..skip {
                self.note_loss(1.0);
            }
            self.counters.lost += skip;
            p += skip;
            self.play = Some(p);
        }
        let mut ahead_ms = if n >= p {
            (n - p + 1) as f32 * self.frame_ms
        } else {
            0.0
        };
        // Far too much: back to the target at once.
        if ahead_ms > self.max_ms + self.frame_ms {
            let keep = (self.target_ms() / self.frame_ms).ceil() as u64;
            let to = n + 1 - keep.max(1);
            self.counters.skips += to - p;
            self.pass_over(to);
            p = to;
            self.play = Some(p);
            ahead_ms = (n - p + 1) as f32 * self.frame_ms;
            self.window = 0;
            self.window_min = f32::MAX;
        }
        self.level_ema += (ahead_ms - self.level_ema) * 0.02;
        self.window_min = self.window_min.min(ahead_ms);
        self.window += 1;
        self.calm += 1;
        if self.calm >= CALM {
            self.calm = 0;
            self.margin_ms = (self.margin_ms - 1.0).max(self.min_ms - self.frame_ms);
        }
        if let Some(f) = self.slots.remove(&p) {
            self.play = Some(p + 1);
            self.stalls = 0;
            self.note_loss(f.missing());
            // (Three frames spare or more for 200 ms: one out now; one spare for a whole
            // window: one out.)
            let spare = self.window_min - self.target_ms();
            if self.window >= WINDOW || (self.window >= WINDOW / 5 && spare >= 3.0 * self.frame_ms)
            {
                self.window = 0;
                self.window_min = f32::MAX;
                if spare >= self.frame_ms
                    && ahead_ms - self.frame_ms >= self.min_ms
                    && let Some(g) = self.slots.remove(&(p + 1))
                {
                    self.play = Some(p + 2);
                    self.counters.drops += 1;
                    self.note_loss(g.missing());
                    return Pop::Splice(f, g);
                }
            }
            return Pop::Play(f);
        }
        if n > p {
            self.play = Some(p + 1);
            self.stalls = 0;
            self.counters.lost += 1;
            self.counters.concealed += 1;
            self.note_loss(1.0);
            return Pop::Lost;
        }
        // Nothing here: late. Wait a frame (the buffer grows), and keep more from now on.
        self.stalls += 1;
        if self.stalls == 1 {
            self.counters.underruns += 1;
            self.margin_ms = (self.margin_ms + self.frame_ms).min(self.max_ms - self.frame_ms);
            self.calm = 0;
            self.window = 0;
            self.window_min = f32::MAX;
        }
        if self.stalls as f32 * self.frame_ms > STOPPED_MS {
            self.counters.restarts += 1;
            self.reset();
            return Pop::Silence;
        }
        self.counters.concealed += 1;
        Pop::Stall
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Entry;

    fn pkt(seq: u32) -> Part {
        Part::from(Audio {
            flow: 1,
            layout: 1,
            seq,
            time: u64::from(seq) * 5_000_000,
            frame_samples: 240,
            part: 0,
            parts: 1,
            flags: 0,
            entries: vec![Entry {
                id: 1,
                data: vec![seq as u8],
            }],
        })
    }

    /// A packet's frames are moved in, not copied; one not kept (seen
    /// before, late) is given back to be let go outside the lock; a frame's second
    /// packet adds to its first's.
    #[test]
    fn packets_are_moved_in_and_the_unkept_given_back() {
        let mut j = Jitter::new(5.0, 5.0, 5.0, 80.0);
        let mut a = pkt(3);
        a.parts = 2;
        assert!(j.insert(a.clone()).is_none());
        let again = j.insert(a.clone()).expect("a duplicate is given back");
        assert_eq!(again.seq, 3);
        assert_eq!(j.counters.duplicates, 1);
        a.part = 1;
        a.entries = vec![(2, vec![9])];
        assert!(j.insert(a).is_none());
        let Pop::Play(f) = j.pop() else {
            panic!("frame 3 plays");
        };
        assert_eq!(f.entries, vec![(1, vec![3]), (2, vec![9])]);
        let b = pkt(4);
        let ptr = b.entries[0].1.as_ptr();
        assert!(j.insert(b).is_none());
        let Pop::Play(f) = j.pop() else {
            panic!("frame 4 plays");
        };
        assert_eq!(f.entries[0].1.as_ptr(), ptr, "moved, not copied");
        assert!(j.insert(pkt(2)).is_some(), "late: given back");
        assert_eq!(j.counters.late, 1);
    }

    /// Frames played go back to the thread that puts packets in, in lists whose room never
    /// grows; so do those passed over at a start.
    #[test]
    fn frames_played_are_given_back() {
        let mut j = Jitter::new(5.0, 5.0, 5.0, 80.0);
        for s in 0..3 {
            j.insert(pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(2), "the newest");
        let mut mine = Vec::with_capacity(SPENT_ROOM);
        j.swap_spent(&mut mine);
        assert_eq!(mine.iter().map(|f| f.seq).collect::<Vec<_>>(), [0, 1]);
        let mut played: Vec<Frame> = (0..SPENT_ROOM + 3).map(|_| Frame::default()).collect();
        let room = j.spent.capacity();
        j.give_back(&mut played);
        assert_eq!((j.spent.len(), played.len()), (SPENT_ROOM, 3));
        assert_eq!(j.spent.capacity(), room, "never grown");
    }

    fn seq_of(p: &Pop) -> Option<u32> {
        match p {
            Pop::Play(f) => Some(f.seq),
            _ => None,
        }
    }

    /// Starts at the target, plays in order across reordering and duplicates, conceals
    /// a lost frame and moves on, waits (grows) on an underrun.
    #[test]
    fn order_loss_and_underrun() {
        let mut j = Jitter::new(5.0, 15.0, 10.0, 80.0);
        j.insert(pkt(10));
        assert!(matches!(j.pop(), Pop::Silence), "below the target");
        j.insert(pkt(12));
        j.insert(pkt(11));
        j.insert(pkt(11));
        assert_eq!(j.counters.duplicates, 1);
        assert_eq!(seq_of(&j.pop()), Some(10));
        assert_eq!(seq_of(&j.pop()), Some(11));
        j.insert(pkt(14));
        assert_eq!(seq_of(&j.pop()), Some(12));
        assert!(matches!(j.pop(), Pop::Lost));
        assert_eq!(seq_of(&j.pop()), Some(14));
        let target = j.target_ms();
        assert!(matches!(j.pop(), Pop::Stall));
        assert_eq!(j.target_ms(), target + 5.0, "an underrun widens the target");
        // The late frame isn't lost: play waited for it.
        j.insert(pkt(15));
        assert_eq!(seq_of(&j.pop()), Some(15));
        // A frame after its turn: dropped.
        j.insert(pkt(13));
        assert_eq!(j.counters.late, 1);
        assert_eq!(j.counters.lost, 1);
        assert_eq!(j.counters.underruns, 1);
    }

    /// 60 ms lost with 15 ms buffered: what the wait concealed isn't concealed again, and
    /// the delay is the target once the sound is back, not the target and the gap.
    #[test]
    fn frames_lost_in_a_wait_are_concealed_once() {
        let mut j = Jitter::new(5.0, 15.0, 10.0, 100.0);
        for s in 0..53 {
            j.insert(pkt(s));
            if s >= 2 {
                assert_eq!(seq_of(&j.pop()), Some(s - 2));
            }
        }
        // Frames 53 to 64 never come.
        assert_eq!(seq_of(&j.pop()), Some(51));
        assert_eq!(seq_of(&j.pop()), Some(52));
        for _ in 0..10 {
            assert!(matches!(j.pop(), Pop::Stall));
        }
        assert_eq!(j.target_ms(), 20.0);
        for s in 65..68 {
            j.insert(pkt(s));
            assert!(matches!(j.pop(), Pop::Lost), "{s}");
        }
        for s in 68..100 {
            j.insert(pkt(s));
            assert_eq!(seq_of(&j.pop()), Some(s - 3), "20 ms held: the target");
        }
        assert_eq!(j.counters.lost, 12);
        assert_eq!(j.counters.concealed, 13);
        assert_eq!(j.counters.underruns, 1);
        assert_eq!(j.counters.late, 0);
    }

    /// Only late, not lost (a burst after a wait): every frame plays.
    #[test]
    fn frames_late_after_a_wait_all_play() {
        let mut j = Jitter::new(5.0, 15.0, 10.0, 100.0);
        for s in 0..3 {
            j.insert(pkt(s));
        }
        for s in 0..3 {
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        for _ in 0..6 {
            assert!(matches!(j.pop(), Pop::Stall));
        }
        for s in 3..12 {
            j.insert(pkt(s));
        }
        for s in 3..12 {
            assert_eq!(seq_of(&j.pop()), Some(s));
        }
        assert_eq!(j.counters.lost, 0);
    }

    /// Steady arrivals with a frame always spare: the buffer gives it back (crossfaded),
    /// not below its least; 200 ms of nothing is a stop and a fresh start.
    #[test]
    fn shrinks_when_spare_and_restarts_after_a_stop() {
        // At the target of 30 ms (six frames), then a burst of five more at once.
        let mut j = Jitter::new(5.0, 30.0, 10.0, 80.0);
        let mut seq = 0u32;
        for _ in 0..5 {
            j.insert(pkt(seq));
            seq += 1;
        }
        let mut drops = 0;
        for k in 0..1500 {
            for _ in 0..if k == 10 { 6 } else { 1 } {
                j.insert(pkt(seq));
                seq += 1;
            }
            if matches!(j.pop(), Pop::Splice(..)) {
                drops += 1;
            }
        }
        assert_eq!(drops, 5);
        assert_eq!(j.counters.skips, 0);
        assert!((j.level_ms() - 30.0).abs() < 1.0, "{}", j.level_ms());
        // Stopped.
        let mut silence = false;
        for _ in 0..60 {
            if matches!(j.pop(), Pop::Silence) {
                silence = true;
                break;
            }
        }
        assert!(silence && !j.playing());
        assert_eq!(j.counters.restarts, 1);
        // The seq wraps without a fuss.
        let mut j = Jitter::new(5.0, 10.0, 10.0, 80.0);
        j.insert(pkt(u32::MAX - 1));
        j.insert(pkt(u32::MAX));
        let mut got = vec![seq_of(&j.pop())];
        for s in [0, 1] {
            j.insert(pkt(s));
            got.push(seq_of(&j.pop()));
        }
        got.push(seq_of(&j.pop()));
        assert_eq!(got, [Some(u32::MAX - 1), Some(u32::MAX), Some(0), Some(1)]);
    }

    /// Playing starts with the newest frames (those waiting before are passed over); far
    /// too much waiting later (a burst after a stall) jumps back to the target.
    #[test]
    fn far_too_much_jumps_back() {
        let mut j = Jitter::new(5.0, 15.0, 10.0, 50.0);
        for s in 0..40 {
            j.insert(pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(37));
        assert_eq!(j.counters.skips, 37);
        for s in 40..=80 {
            j.insert(pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(78));
        assert_eq!(j.counters.skips, 77);
    }

    /// A target past what the buffer keeps (5 s) is held to it: playing starts.
    #[test]
    fn a_target_past_what_it_keeps_still_starts() {
        let mut j = Jitter::new(5.0, 6000.0, 10.0, 8000.0);
        assert_eq!(j.target_ms(), 5000.0);
        for s in 0..1300 {
            j.insert(pkt(s));
        }
        assert_eq!(seq_of(&j.pop()), Some(300));
    }

    /// A frame of two packets, one lost: played (its channel concealed), the loss seen.
    #[test]
    fn a_part_lost_counts() {
        let mut j = Jitter::new(5.0, 5.0, 5.0, 80.0);
        for s in 0..1500u32 {
            let mut a = pkt(s);
            a.parts = 2;
            j.insert(a.clone());
            if s % 2 == 0 {
                a.part = 1;
                j.insert(a.clone());
            }
            assert!(matches!(j.pop(), Pop::Play(_) | Pop::Splice(..)));
        }
        assert!((j.loss() - 0.25).abs() < 0.05, "{}", j.loss());
    }
}
