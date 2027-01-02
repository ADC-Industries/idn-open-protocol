//! The access units on their way through the hardware decoder, by plain rules (nothing of
//! Android's here): what waits for the decoder and until when, what is dropped, when a
//! keyframe is waited for, and which moment a decoded picture belongs to. `android.rs`
//! does what this says with MediaCodec.

use crate::keepup::DecoderLoad;
use crate::player::DECODE_AHEAD;
use idn_open_protocol::codec::Codec;
use idn_open_protocol::input::CompressedVideo;
use std::collections::VecDeque;
use std::sync::Arc;

/// A picture whose moment passed by more than this is dropped, not shown late.
pub const LATE_NS: i64 = 40_000_000;
/// Access units whose time has come waiting at most (about 2 s at 60 fps): more and all
/// that wait are dropped up to the next keyframe (the decoder can't keep up).
pub const MAX_WAITING: usize = 120;
/// Bytes of access units waiting only for their time (synced ones, however long the wall's
/// delay and however many pictures a second) at most: 2 s of over 250 Mb/s. With that many
/// they are dropped as past [`MAX_WAITING`], so that a feed can't fill the memory.
pub const MAX_EARLY_BYTES: usize = 64 << 20;
/// A decoder with pictures to work on that gives none for this long (ns) has gone silent:
/// it is opened again. One just opened has [`FIRST_NS`] for its first.
pub const SILENT_NS: i64 = 3_000_000_000;
pub const FIRST_NS: i64 = 8_000_000_000;
/// And only with at least this many units due since: a decoder may keep up to 16 pictures
/// to put them in order, which on a feed of few pictures a second take longer than that.
pub const SILENT_UNITS: usize = 32;
/// Access units remembered in the decoder at most.
pub const MAX_PENDING: usize = 64;

/// A stamped picture further ahead than this waits for a clock's step, not for its moment:
/// shown at once.
pub const MOST_AHEAD_NS: i64 = 10_000_000_000;
/// Notes of decoded pictures kept until they are read ([`Queue::ready`]), at most.
const MAX_READY: usize = 256;

/// When a picture is to be on the screen. Times in ns of the monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// At this moment (a wall's).
    At(i64),
    /// The queue's delay in force ([`Queue::follow`]) after its stamp.
    Stamped(Stamped),
}

/// A picture placed by its stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamped {
    /// The moment it is stamped with, and when it arrived.
    pub stamp: i64,
    pub came: i64,
    /// How long it was kept from the decoder because its time hadn't come.
    held: i64,
}

impl When {
    /// Stamped `stamp`, come at `came`.
    pub fn stamped(stamp: i64, came: i64) -> When {
        When::Stamped(Stamped {
            stamp,
            came,
            held: 0,
        })
    }

    /// Its moment with the delay `delay` in force.
    fn moment(self, delay: i64) -> i64 {
        match self {
            When::At(at) => at,
            When::Stamped(s) => s.stamp.saturating_add(delay),
        }
    }
}

/// A stamped picture came out of the decoder: what it says of how late pictures are ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ready {
    pub stamp: i64,
    pub came: i64,
    /// When it would have been ready had it gone to the decoder as it came.
    pub ready: i64,
    /// How long after it came it was kept from the decoder.
    pub held: i64,
}

/// An access unit waiting to go to the decoder until shortly before its moment (a long
/// delay waits here, compressed, not in the decoder's buffers).
#[derive(Debug)]
pub struct Waiting {
    pub data: Arc<Vec<u8>>,
    pub keyframe: bool,
    pub codec: Codec,
    pub size: (u32, u32),
    pub us: u64,
    pub at: When,
}

impl Waiting {
    /// Whether its time to go to the decoder has come at `now` (monotonic ns):
    /// `DECODE_AHEAD` before its moment, with the delay `delay` for stamped ones.
    fn is_due(&self, now: i64, delay: i64) -> bool {
        let at = self.at.moment(delay);
        at - DECODE_AHEAD.as_nanos() as i64 <= now
            || (matches!(self.at, When::Stamped(_)) && at - now > MOST_AHEAD_NS)
    }
}

/// Access units in one open decoder, in decode order: their presentation time (µs, as
/// queued) and when they should be on screen. Output
/// comes in presentation order (B-pictures): each is found by its exact time.
#[derive(Debug, Default)]
pub struct Pending(VecDeque<(u64, When)>);

impl Pending {
    fn has(&self, us: u64) -> bool {
        self.0.iter().any(|(p, _)| *p == us)
    }

    fn push(&mut self, us: u64, at: When) {
        self.0.push_back((us, at));
        while self.0.len() > MAX_PENDING {
            self.0.pop_front();
        }
    }

    /// When the picture that came out with time `us` is to be shown; it is forgotten.
    fn take(&mut self, us: u64) -> Option<When> {
        let i = self.0.iter().position(|(p, _)| *p == us)?;
        self.0.remove(i).map(|(_, at)| at)
    }
}

/// What to do for the first access unit waiting.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// It goes to the open decoder.
    Feed,
    /// A decoder is opened for it first (the one open, if any, closed): codec and size.
    Open(Codec, (u32, u32)),
    /// Nothing to start on: it was dropped.
    Dropped,
}

/// What to do with a decoded picture.
#[derive(Debug, PartialEq, Eq)]
pub enum Release {
    /// Its moment has passed: not shown.
    Late,
    /// Shown at this moment (monotonic ns).
    At(i64),
    /// Shown at once (a stamped one whose moment has come, or one no longer known).
    Now,
}

/// The access units waiting for the decoder, and the counts kept on the way.
#[derive(Debug, Default)]
pub struct Queue {
    waiting: VecDeque<Waiting>,
    pub shown: u64,
    pub dropped: u64,
    /// Of `dropped`, pictures whose moment had passed; and times the access units
    /// waiting overflowed (the decoder can't keep up).
    late: u64,
    overflows: u64,
    /// A picture went to the screen since the player last asked.
    shown_since: bool,
    /// Since the last picture out (or the decoder's opening): when the first unit was due
    /// for it (monotonic ns), and how many went into it or were dropped waiting for it.
    quiet_from: Option<i64>,
    quiet_units: usize,
    /// The decoder open gave a picture.
    came: bool,
    /// Waiting for a keyframe to start on (after a reset or an overflow).
    need_key: bool,
    /// That wait is for the first keyframe since the Surface came back: the pictures up to
    /// it couldn't have been shown, and don't count as dropped.
    coming_back: bool,
    /// How long after its stamp a stamped picture is shown (ns).
    delay: i64,
    /// Stamped pictures that came out since this was last read.
    ready: VecDeque<Ready>,
}

impl Queue {
    /// Stamped pictures are shown `delay` ns after their stamps from now on, those that wait
    /// already too.
    pub fn follow(&mut self, delay: i64) {
        self.delay = delay;
    }

    /// The stamped pictures that came out of the decoder since this was last asked.
    pub fn ready(&mut self) -> Vec<Ready> {
        self.ready.drain(..).collect()
    }

    /// The decoder is gone (it failed, or didn't take the new Surface): on from a keyframe.
    pub fn need_key(&mut self) {
        self.need_key = true;
    }

    /// An access unit came with no Surface to show it on: on from a keyframe once there is
    /// one, and nothing counted as dropped.
    pub fn no_surface(&mut self) {
        self.need_key = true;
        self.coming_back = true;
    }

    /// The Surface went: what waits is let go, and then as [`no_surface`](Self::no_surface).
    pub fn surface_gone(&mut self) {
        self.clear();
        self.no_surface();
    }

    /// What waits is let go, uncounted.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.heard();
    }

    /// Nothing is owed by the decoder: counted anew.
    fn heard(&mut self) {
        self.quiet_from = None;
        self.quiet_units = 0;
    }

    /// A decoder was opened.
    pub fn opened(&mut self) {
        self.heard();
        self.came = false;
    }

    /// The first access unit waiting is offered to the open decoder at `now`.
    pub fn offered(&mut self, now: i64) {
        self.quiet_from.get_or_insert(now);
    }

    /// Whether the open decoder has gone silent at `now`: pictures given or waiting for it,
    /// none out for [`SILENT_NS`], and no error (some stop like that until opened again).
    /// Units waiting only for their time don't count.
    pub fn silent(&self, now: i64) -> bool {
        let most = if self.came { SILENT_NS } else { FIRST_NS };
        self.quiet_from.is_some_and(|t| now - t >= most)
            && self.quiet_units
                + self
                    .waiting
                    .iter()
                    .filter(|w| w.is_due(now, self.delay))
                    .count()
                >= SILENT_UNITS
    }

    /// A new feed: nothing waits, and it is taken from whatever comes first.
    pub fn reset(&mut self) {
        self.clear();
        self.need_key = false;
        self.coming_back = false;
        self.ready.clear();
    }

    /// `take_shared` at the clock's 0, with a copy of the unit's own bytes, to be shown at
    /// `at` (`None`: at the clock's 0, so due at once).
    #[cfg(test)]
    pub fn take(
        &mut self,
        v: &CompressedVideo,
        at: Option<i64>,
        pending: Option<&Pending>,
    ) -> bool {
        let at = When::At(at.unwrap_or(0));
        self.take_shared(v, Arc::new(v.data.clone()), at, pending, 0)
    }

    /// Whether as many wait at `now` as may: units the decoder should have had by now, or
    /// too many bytes of early ones. (Early ones counted as if the decoder were behind: a
    /// feed of many pictures a second on a wall with a long delay was dropped over and over.)
    fn full(&self, now: i64) -> bool {
        let (mut due, mut early_bytes) = (0, 0);
        for w in &self.waiting {
            if w.is_due(now, self.delay) {
                due += 1;
            } else {
                early_bytes += w.data.len();
            }
        }
        due >= MAX_WAITING || early_bytes >= MAX_EARLY_BYTES
    }

    /// Takes access unit `v`, come at `now` (monotonic ns) to be on screen at `at`, with
    /// `pending` in the open decoder. `false`: it was let go, a keyframe is waited for. Its
    /// bytes are `data` (`v.data` isn't read), shared with whoever else keeps them.
    pub fn take_shared(
        &mut self,
        v: &CompressedVideo,
        data: Arc<Vec<u8>>,
        at: When,
        pending: Option<&Pending>,
        now: i64,
    ) -> bool {
        if self.need_key && !v.keyframe {
            if !self.coming_back {
                self.dropped += 1;
            }
            return false;
        }
        self.need_key = false;
        self.coming_back = false;
        if self.full(now) {
            // The decoder can't keep up: what waits goes, up to a keyframe.
            let n = self.waiting.len() as u64;
            self.quiet_units += self
                .waiting
                .iter()
                .filter(|w| w.is_due(now, self.delay))
                .count();
            self.waiting.clear();
            self.dropped += n;
            self.overflows += 1;
            if !v.keyframe {
                self.need_key = true;
                self.dropped += 1;
                return false;
            }
        }
        // Presentation times in µs as the sender stamped them (B-pictures come out in
        // this order); one already given out is moved on by a µs.
        let mut us = (v.pts.max(0) / 10) as u64;
        while self.waiting.iter().any(|w| w.us == us) || pending.is_some_and(|p| p.has(us)) {
            us += 1;
        }
        if let When::At(at) = at {
            self.sooner(us, at);
        }
        self.waiting.push_back(Waiting {
            data,
            keyframe: v.keyframe,
            codec: v.codec,
            size: (v.header.width, v.header.height),
            us,
            at,
        });
        true
    }

    /// The unit with time `us` is to be on screen at `at`. Where one before it that waits has a
    /// later moment, the wall's delay fell meanwhile, and all before it go as much sooner:
    /// waiting for their old moments they would keep this one from the decoder until long
    /// after its own, and with it all that came while the delay was the longer one.
    fn sooner(&mut self, us: u64, at: i64) {
        let moved = |w: &Waiting| match w.at {
            When::At(was) if w.us < us => Some((was, was > at)),
            _ => None,
        };
        if !self.waiting.iter().filter_map(moved).any(|(_, over)| over) {
            return;
        }
        for w in &mut self.waiting {
            if let Some((was, _)) = moved(w) {
                let before = i64::try_from((us - w.us).saturating_mul(1000)).unwrap_or(i64::MAX);
                w.at = When::At(was.min(at.saturating_sub(before)));
            }
        }
    }

    /// The first access unit waiting, if its time has come at `now` (monotonic ns):
    /// `DECODE_AHEAD` before its moment.
    pub fn due(&self, now: i64) -> Option<&Waiting> {
        self.waiting.front().filter(|w| w.is_due(now, self.delay))
    }

    /// What to do for the first access unit waiting (`None`: none waits), with a decoder
    /// `open` for a codec, a size and a turn, and `turn` the one asked for now.
    pub fn step(&mut self, open: Option<(Codec, (u32, u32), u16)>, turn: u16) -> Option<Step> {
        let w = self.waiting.front()?;
        // (A new turn waits for a keyframe: the pictures up to it stay as they were.)
        let fits = open.is_some_and(|(which, size, turned)| {
            which == w.codec && size == w.size && (!w.keyframe || turned == turn)
        });
        if fits {
            return Some(Step::Feed);
        }
        if w.keyframe {
            return Some(Step::Open(w.codec, w.size));
        }
        // Nothing to start on: dropped up to the next keyframe.
        self.waiting.pop_front();
        self.dropped += 1;
        Some(Step::Dropped)
    }

    /// The first access unit waiting went into the decoder.
    pub fn fed(&mut self, pending: &mut Pending) {
        if let Some(mut w) = self.waiting.pop_front() {
            if let When::Stamped(s) = &mut w.at {
                let moment = s.stamp.saturating_add(self.delay);
                let due = moment - DECODE_AHEAD.as_nanos() as i64;
                if moment - s.came <= MOST_AHEAD_NS {
                    s.held = (due - s.came).max(0);
                }
            }
            pending.push(w.us, w.at);
            self.quiet_units += 1;
        }
    }

    /// The first access unit waiting made the decoder fail: let go (the caller counts the
    /// error).
    pub fn failed(&mut self) {
        self.waiting.pop_front();
    }

    /// What to do at `now` (monotonic ns) with the picture that came out of the decoder
    /// with time `us`: dropped when late, else shown. Counted here. (A stamped one is
    /// never dropped: late, it is shown at once, and its lateness is learned from.)
    pub fn release(&mut self, pending: &mut Pending, us: u64, now: i64) -> Release {
        self.heard();
        self.came = true;
        match pending.take(us) {
            Some(When::At(ns)) if ns < now - LATE_NS => {
                self.dropped += 1;
                self.late += 1;
                Release::Late
            }
            at => {
                self.shown += 1;
                self.shown_since = true;
                match at {
                    None => Release::Now,
                    Some(When::At(ns)) => Release::At(ns),
                    Some(When::Stamped(s)) => self.release_stamped(s, now),
                }
            }
        }
    }

    fn release_stamped(&mut self, s: Stamped, now: i64) -> Release {
        if self.ready.len() >= MAX_READY {
            self.ready.pop_front();
        }
        self.ready.push_back(Ready {
            stamp: s.stamp,
            came: s.came,
            ready: (now - s.held).max(s.came),
            held: s.held,
        });
        let moment = s.stamp.saturating_add(self.delay);
        if moment <= now || moment - now > MOST_AHEAD_NS {
            Release::Now
        } else {
            Release::At(moment)
        }
    }

    /// Whether a picture went to the screen since this was last asked.
    pub fn shown_since(&mut self) -> bool {
        std::mem::take(&mut self.shown_since)
    }

    /// How the decoder keeps up.
    pub fn load(&self) -> DecoderLoad {
        DecoderLoad {
            late: self.late,
            overflows: self.overflows,
            waiting: self.waiting.len() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::media::VideoHeader;
    use std::time::Instant;

    const SIZE: (u32, u32) = (1920, 1080);
    const MS: i64 = 1_000_000;

    fn unit(keyframe: bool, pts: i64) -> CompressedVideo {
        CompressedVideo {
            header: VideoHeader {
                fourcc: Codec::H264.fourcc(),
                width: SIZE.0,
                height: SIZE.1,
                frame_rate_n: 60,
                frame_rate_d: 1,
                aspect_ratio: 16.0 / 9.0,
                field_id: 0,
                stream: 1,
                timecode: pts,
                timestamp: 0,
                metadata: None,
            },
            codec: Codec::H264,
            keyframe,
            data: vec![7; 3],
            extra: Vec::new(),
            pts,
            dts: pts,
            received: Instant::now(),
            present_at: None,
            present_site_us: None,
        }
    }

    fn key(pts: i64) -> CompressedVideo {
        unit(true, pts)
    }

    fn delta(pts: i64) -> CompressedVideo {
        unit(false, pts)
    }

    /// The times of what waits, in order.
    fn times(q: &Queue) -> Vec<u64> {
        q.waiting.iter().map(|w| w.us).collect()
    }

    /// An open decoder that fits [`unit`]'s, not turned.
    fn fitting() -> Option<(Codec, (u32, u32), u16)> {
        Some((Codec::H264, SIZE, 0))
    }

    #[test]
    fn units_wait_in_order_with_what_the_decoder_needs() {
        let mut q = Queue::default();
        assert!(q.due(0).is_none());
        assert_eq!(q.step(fitting(), 0), None);
        assert!(q.take(&key(1000), Some(5), None));
        assert!(q.take(&delta(2000), Some(5), None));
        assert_eq!(times(&q), [100, 200], "100 ns units as µs");
        let w = q.due(0).unwrap();
        assert_eq!((w.keyframe, w.codec, w.size), (true, Codec::H264, SIZE));
        assert_eq!((w.data.as_slice(), w.at), (&[7u8, 7, 7][..], When::At(5)));
        assert_eq!(q.load().waiting, 2);
        assert_eq!(q.dropped, 0);
    }

    #[test]
    fn a_time_given_out_is_moved_on() {
        let mut q = Queue::default();
        let mut inside = Pending::default();
        inside.push(100, When::At(0));
        inside.push(102, When::At(0));
        assert!(q.take(&key(1000), None, Some(&inside)));
        // 101 waits now, 100 and 102 are in the decoder.
        assert!(q.take(&delta(1000), None, Some(&inside)));
        assert_eq!(times(&q), [101, 103]);
        // Before the sender's zero: from 0 on.
        assert!(q.take(&delta(-50), None, Some(&inside)));
        assert!(q.take(&delta(-50), None, None));
        assert_eq!(times(&q), [101, 103, 0, 1]);
    }

    #[test]
    fn a_synced_unit_waits_until_shortly_before_its_moment() {
        let ahead = DECODE_AHEAD.as_nanos() as i64;
        let at = 10_000 * MS;
        let mut q = Queue::default();
        q.take(&key(10), Some(at), None);
        q.take(&delta(0), None, None);
        assert!(q.due(at - ahead - 1).is_none(), "too early");
        assert!(q.due(at - ahead).is_some_and(|w| w.at == When::At(at)));
        // One shown before it that comes after it (a B-picture) is due already, but behind it.
        q.fed(&mut Pending::default());
        assert!(q.due(0).is_some_and(|w| w.at == When::At(0)));
    }

    /// The wall's delay falls from 500 to 60 ms while units wait: those go to the decoder as
    /// much sooner, and what follows them is in time.
    #[test]
    fn units_that_wait_go_sooner_when_the_delay_falls() {
        let ahead = DECODE_AHEAD.as_nanos() as i64;
        let (mut q, mut inside) = (Queue::default(), Pending::default());
        // 25 a second, each taken and here at the same time.
        let period = 40 * MS;
        let come = |q: &mut Queue, n: i64, delay: i64| {
            let v = unit(n == 0, n * period / 100);
            let at = When::At(n * period + delay);
            assert!(q.take_shared(&v, Arc::new(vec![7]), at, None, n * period));
        };
        for n in 0..4 {
            come(&mut q, n, 500 * MS);
        }
        assert!(q.due(3 * period).is_none(), "early");
        come(&mut q, 4, 60 * MS);
        let moments: Vec<_> = q.waiting.iter().map(|w| w.at).collect();
        let by_the_new_delay = (0..5).map(|n| When::At(n * period + 60 * MS));
        assert!(by_the_new_delay.eq(moments));
        // All before the newest go in at once, and that one in time.
        let now = (4 * period + 60 * MS - ahead).max(4 * period);
        while q.due(now).is_some() {
            q.fed(&mut inside);
        }
        assert_eq!(q.load().waiting, 0);
        // (Out in order; the ones whose moment is long past aren't shown.)
        let out = (0..5).map(|n| q.release(&mut inside, (n * period / 1000) as u64, now));
        let shown: Vec<_> = out.filter(|r| *r != Release::Late).collect();
        assert_eq!(shown.last(), Some(&Release::At(4 * period + 60 * MS)));
        assert!(shown.len() < 5);
        // A rise, and pictures that come in another order than they are shown: as they are.
        let mut q = Queue::default();
        for (n, ms) in [(0, 60), (2, 140), (1, 100), (3, 620)] {
            let v = unit(n == 0, n * period / 100);
            assert!(q.take(&v, Some(ms * MS), None));
        }
        let moments: Vec<_> = q.waiting.iter().map(|w| w.at).collect();
        assert_eq!(moments, [60, 140, 100, 620].map(|ms| When::At(ms * MS)));
    }

    #[test]
    fn without_a_decoder_only_a_keyframe_starts_one() {
        let mut q = Queue::default();
        q.take(&delta(0), None, None);
        q.take(&delta(10), None, None);
        q.take(&key(20), None, None);
        assert_eq!(q.step(None, 0), Some(Step::Dropped));
        assert_eq!(q.step(None, 0), Some(Step::Dropped));
        assert_eq!(q.dropped, 2);
        assert_eq!(q.step(None, 0), Some(Step::Open(Codec::H264, SIZE)));
        // Still there: it goes in once the decoder is open.
        assert_eq!(times(&q), [2]);
        assert_eq!(q.step(fitting(), 0), Some(Step::Feed));
        assert_eq!((times(&q), q.dropped), (vec![2], 2));
    }

    #[test]
    fn another_codec_size_or_turn_opens_the_decoder_again_at_a_keyframe() {
        let others = [
            Some((Codec::Hevc, SIZE, 0)),
            Some((Codec::H264, (1280, 720), 0)),
        ];
        for open in others {
            let mut q = Queue::default();
            q.take(&delta(0), None, None);
            q.take(&key(10), None, None);
            assert_eq!(q.step(open, 0), Some(Step::Dropped), "{open:?}");
            assert_eq!(q.step(open, 0), Some(Step::Open(Codec::H264, SIZE)));
        }
        // A new turn alone: the pictures up to the keyframe go in as they were.
        let mut q = Queue::default();
        let mut inside = Pending::default();
        q.take(&delta(0), None, None);
        q.take(&key(10), None, None);
        assert_eq!(q.step(fitting(), 90), Some(Step::Feed));
        q.fed(&mut inside);
        assert_eq!(
            q.step(fitting(), 90),
            Some(Step::Open(Codec::H264, SIZE)),
            "turned from the keyframe on"
        );
        assert_eq!(q.dropped, 0);
    }

    #[test]
    fn a_failed_decoder_goes_on_from_a_keyframe() {
        let mut q = Queue::default();
        q.take(&key(0), None, None);
        q.failed();
        q.need_key();
        assert_eq!((q.load().waiting, q.dropped), (0, 0));
        assert!(!q.take(&delta(10), None, None));
        assert!(!q.take(&delta(20), None, None));
        assert_eq!(q.dropped, 2);
        assert!(q.take(&key(30), None, None));
        assert!(q.take(&delta(40), None, None), "on from the keyframe");
        assert_eq!((times(&q), q.dropped), (vec![3, 4], 2));
    }

    #[test]
    fn what_no_surface_could_show_is_not_counted() {
        let mut q = Queue::default();
        q.take(&key(0), None, None);
        q.surface_gone();
        assert_eq!(q.load().waiting, 0);
        q.no_surface();
        // Back: up to the keyframe nothing could have been shown.
        assert!(!q.take(&delta(10), None, None));
        assert_eq!(q.dropped, 0);
        assert!(q.take(&key(20), None, None));
        // A later wait for a keyframe counts again.
        q.need_key();
        assert!(!q.take(&delta(30), None, None));
        assert_eq!(q.dropped, 1);
    }

    #[test]
    fn an_overflow_drops_what_waits_up_to_a_keyframe() {
        let full = || {
            let mut q = Queue::default();
            q.take(&key(0), None, None);
            for n in 1..MAX_WAITING as i64 {
                assert!(q.take(&delta(n * 10), None, None));
            }
            assert_eq!((q.load().waiting, q.load().overflows), (120, 0));
            q
        };
        // By a keyframe: it is kept.
        let mut q = full();
        assert!(q.take(&key(5000), None, None));
        assert_eq!(times(&q), [500]);
        assert_eq!((q.dropped, q.load().overflows), (120, 1));
        // By another: it goes too, and the next ones up to a keyframe.
        let mut q = full();
        assert!(!q.take(&delta(5000), None, None));
        assert_eq!(
            (q.load().waiting, q.dropped, q.load().overflows),
            (0, 121, 1)
        );
        assert!(!q.take(&delta(5010), None, None));
        assert_eq!((q.dropped, q.load().overflows), (122, 1));
        assert!(q.take(&key(5020), None, None));
    }

    /// Units that only wait for their moment are no sign of a slow decoder: a feed of many
    /// pictures a second on a wall with a long delay keeps them all.
    #[test]
    fn early_units_are_not_an_overflow() {
        let mut q = Queue::default();
        let at = 2_000 * MS;
        assert!(q.take(&key(0), Some(at), None));
        for n in 1..200 {
            assert!(q.take(&delta(n * 10), Some(at), None), "unit {n}");
        }
        assert_eq!(
            (q.load().waiting, q.dropped, q.load().overflows),
            (200, 0, 0)
        );
        // Their time come and none taken by the decoder: now it is behind.
        let v = delta(5000);
        assert!(!q.take_shared(&v, Arc::new(vec![7]), When::At(at), None, at));
        assert_eq!(
            (q.load().waiting, q.dropped, q.load().overflows),
            (0, 201, 1)
        );
    }

    #[test]
    fn early_units_are_held_to_their_bytes() {
        let mut q = Queue::default();
        let at = When::At(2_000 * MS);
        // (One block of bytes, shared.)
        let quarter = Arc::new(vec![0; MAX_EARLY_BYTES / 4]);
        assert!(q.take_shared(&key(0), quarter.clone(), at, None, 0));
        for n in 1..4 {
            assert!(q.take_shared(&delta(n * 10), quarter.clone(), at, None, 0));
        }
        assert_eq!((q.load().waiting, q.dropped), (4, 0));
        assert!(!q.take_shared(&delta(40), quarter.clone(), at, None, 0));
        assert_eq!((q.load().waiting, q.dropped, q.load().overflows), (0, 5, 1));
        assert!(q.take_shared(&key(50), quarter, at, None, 0));
    }

    #[test]
    fn a_picture_is_shown_at_its_moment_or_dropped_late() {
        let (mut q, mut inside) = (Queue::default(), Pending::default());
        let now = 1000 * MS;
        assert!(!q.shown_since());
        // Out in another order than in (B-pictures).
        inside.push(1, When::At(now + 5 * MS));
        inside.push(2, When::At(now - LATE_NS));
        inside.push(3, When::At(now - LATE_NS - 1));
        assert_eq!(q.release(&mut inside, 3, now), Release::Late);
        assert!(!q.shown_since());
        assert_eq!((q.shown, q.dropped, q.load().late), (0, 1, 1));
        assert_eq!(
            q.release(&mut inside, 2, now),
            Release::At(now - LATE_NS),
            "a little late is shown"
        );
        assert_eq!(q.release(&mut inside, 1, now), Release::At(now + 5 * MS));
        // One not known (no longer remembered): shown at once.
        assert_eq!(q.release(&mut inside, 1, now), Release::Now);
        assert_eq!((q.shown, q.dropped, q.load().late), (3, 1, 1));
        assert!(q.shown_since());
        assert!(!q.shown_since(), "said once");
    }

    /// A decoder that takes pictures and gives none is silent after a while, not one that
    /// has little to work on or whose units wait for their moment.
    #[test]
    fn a_decoder_that_gives_nothing_is_silent() {
        let (mut q, mut inside) = (Queue::default(), Pending::default());
        let mut n = 0;
        let mut feed = |q: &mut Queue, inside: &mut Pending, units: usize, now: i64| {
            for _ in 0..units {
                q.take(&key(n * 10), None, None);
                n += 1;
                q.offered(now);
                q.fed(inside);
            }
        };
        q.opened();
        feed(&mut q, &mut inside, SILENT_UNITS, 0);
        // The first picture may take longer.
        assert!(!q.silent(SILENT_NS));
        assert!(q.silent(FIRST_NS));
        q.release(&mut inside, 1, SILENT_NS);
        assert!(!q.silent(i64::MAX), "nothing owed");
        feed(&mut q, &mut inside, SILENT_UNITS - 1, 0);
        assert!(!q.silent(2 * FIRST_NS), "too few to say");
        // One more that it doesn't take counts too, once due.
        q.take(&key(9_000), Some(20 * FIRST_NS), None);
        assert!(!q.silent(2 * FIRST_NS), "early");
        assert!(q.silent(20 * FIRST_NS));
        q.clear();
        assert!(!q.silent(i64::MAX));
    }

    /// A stamped picture goes to the decoder shortly before its moment and is shown at it,
    /// by the delay in force at that time, also when that changed while it waited.
    #[test]
    fn a_stamped_picture_is_shown_the_delay_after_its_stamp() {
        let (mut q, mut inside) = (Queue::default(), Pending::default());
        let ahead = DECODE_AHEAD.as_nanos() as i64;
        let (stamp, came) = (1_000 * MS, 1_010 * MS);
        q.follow(300 * MS);
        let v = key(0);
        assert!(q.take_shared(
            &v,
            Arc::new(vec![7]),
            When::stamped(stamp, came),
            None,
            came
        ));
        assert!(q.due(stamp + 300 * MS - ahead - 1).is_none(), "too early");
        // The delay rises: later by as much.
        q.follow(320 * MS);
        assert!(q.due(stamp + 320 * MS - ahead - 1).is_none());
        let fed = stamp + 320 * MS - ahead;
        assert!(q.due(fed).is_some());
        q.fed(&mut inside);
        // Decoded in 12 ms.
        let r = q.release(&mut inside, 0, fed + 12 * MS);
        assert_eq!(r, Release::At(stamp + 320 * MS));
        // The time it was kept waiting is not the decoder's: ready 12 ms after it came.
        let ready = came + 12 * MS;
        let held = fed - came;
        let said = Ready {
            stamp,
            came,
            ready,
            held,
        };
        assert_eq!(q.ready(), [said]);
        assert!(q.ready().is_empty(), "said once");
    }

    /// A stamped picture that is ready after its moment is shown at once and says how late
    /// it was; it is no sign of a slow decoder. One stamped by a clock that was set waits
    /// for nothing.
    #[test]
    fn a_late_stamped_picture_is_shown_and_learned_from() {
        let (mut q, mut inside) = (Queue::default(), Pending::default());
        q.follow(50 * MS);
        let (stamp, came) = (1_000 * MS, 1_200 * MS);
        let far = came + 2 * MOST_AHEAD_NS;
        for (n, stamp) in [stamp, far].into_iter().enumerate() {
            let v = key(n as i64 * 10);
            assert!(q.take_shared(
                &v,
                Arc::new(vec![7]),
                When::stamped(stamp, came),
                None,
                came
            ));
            assert!(q.due(came).is_some(), "at once");
            q.fed(&mut inside);
            let r = q.release(&mut inside, n as u64, came + 20 * MS);
            assert_eq!(r, Release::Now);
        }
        assert_eq!((q.shown, q.dropped, q.load().late), (2, 0, 0));
        let ready = came + 20 * MS;
        let said = Ready {
            stamp,
            came,
            ready,
            held: 0,
        };
        assert_eq!(q.ready()[0], said);
    }

    #[test]
    fn only_so_many_are_remembered_in_the_decoder() {
        let (mut q, mut inside) = (Queue::default(), Pending::default());
        for n in 0..=MAX_PENDING as i64 {
            q.take(&key(n * 10), Some(n), Some(&inside));
            q.fed(&mut inside);
        }
        assert_eq!(inside.0.len(), MAX_PENDING);
        assert!(!inside.has(0), "the oldest forgotten");
        assert_eq!(inside.take(1), Some(When::At(1)));
        assert_eq!(q.load().waiting, 0);
    }

    #[test]
    fn a_reset_forgets_the_wait_for_a_keyframe() {
        let mut q = Queue::default();
        q.take(&key(0), None, None);
        q.surface_gone();
        q.reset();
        assert!(q.take(&delta(10), None, None));
        q.reset();
        assert_eq!((q.load().waiting, q.dropped), (0, 0));
    }
}
