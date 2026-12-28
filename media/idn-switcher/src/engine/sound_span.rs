//! The samples one frame carries. After a stall of the frame clock that is its own share and
//! that of the frames passed over: taken from the lanes in pieces of a frame, and stamped from
//! where the first of them belongs. (Stamped as the frame's own, all of it was late by the
//! stall: a recording had a hole of that length, then lost as much sound.)

use super::*;

/// The most sound a frame carries, that of passed-over frames and its own, seconds: an output
/// takes no longer block.
const CAUGHT_UP_S: u64 = 1;

/// Sound gone from a lane during a stall is taken for such from this long on, 100 ns: under
/// it, a source's stamps may jitter.
const MISSED: i64 = 200_000;

/// The most let go from a lane at once, seconds: it holds no more.
const LET_GO_S: usize = 5;

/// One frame's sound, in samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) rate: u32,
    /// All it carries.
    pub(super) n: usize,
    /// Of them, the first ones: those of the frames passed over before it.
    pub(super) extra: usize,
    /// What isn't carried at all, from before those: older than [`CAUGHT_UP_S`].
    pub(super) gone: usize,
}

impl Span {
    /// Frame `k`'s, of `num`/`den` a second, `sent` samples having gone before it.
    pub(super) fn of(rate: u32, (num, den): (u64, u64), k: u64, sent: u64) -> Span {
        let hz = u64::from(rate);
        let at = |k: u64| hz * k * den / num;
        let from = sent.max(at(k + 1).saturating_sub(hz * CAUGHT_UP_S));
        let n = at(k + 1).saturating_sub(from);
        Span {
            rate,
            n: n as usize,
            extra: n.saturating_sub(at(k + 1) - at(k)) as usize,
            gone: (from - sent) as usize,
        }
    }

    /// The frame's own share.
    pub(super) fn own(&self) -> usize {
        self.n - self.extra
    }

    /// `samples` as time, 100 ns.
    pub(super) fn time(&self, samples: usize) -> i64 {
        samples as i64 * 10_000_000 / i64::from(self.rate.max(1))
    }

    /// How much earlier than the frame its first sample belongs, 100 ns.
    pub(super) fn early(&self) -> i64 {
        self.time(self.extra)
    }

    /// What is done to a lane whose sound's times aren't known: all that is gone let go.
    pub(super) fn plain(&self) -> Skip {
        Skip {
            let_go: self.gone,
            silent: 0,
        }
    }
}

/// How a lane is brought to a span's first sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Skip {
    /// Samples taken from it for nothing.
    pub(super) let_go: usize,
    /// Samples of silence in place of what it hasn't got any more.
    pub(super) silent: usize,
}

/// Where a lane is in its source's time.
#[derive(Default)]
pub(super) struct Place {
    /// The time of the sample after the last one taken (100 ns).
    next: Option<i64>,
}

impl Place {
    /// `span` is taken from the lane now, its next sample being of the time `front`. A lane
    /// that plays by its level lets a long backlog go: what it left out is silence, before
    /// what it still has. (Behind it, the lane ran dry and its sound was early.)
    pub(super) fn step(&mut self, front: Option<i64>, span: &Span) -> Skip {
        let mut skip = span.plain();
        if span.extra > 0
            && let (Some(next), Some(front)) = (self.next, front)
            && front - next > MISSED
        {
            let missed = ((front - next) as i128 * i128::from(span.rate) / 10_000_000) as usize;
            skip = Skip {
                let_go: span.gone.saturating_sub(missed),
                silent: missed.saturating_sub(span.gone).min(span.extra),
            };
        }
        self.next = front.map(|f| f + span.time(skip.let_go + span.n - skip.silent));
        skip
    }
}

/// The last lags between an input's sound and its picture, one for each of its last 15
/// pictures, taken with the first frame that shows it.
///
/// A picture shown again is no new lag: the sound has gone on by a frame since. (Counted, a
/// source of half the program's frames gave two lags a frame apart in turn, eight of the one
/// and seven of the other in the window, and with each frame the other way round: every
/// block of the program's sound was stamped a frame off the one before.)
///
/// What counts is their median: where pictures arrive close to the frame clock's tick, some
/// frames show a picture one newer than the rest, and a smoothed mean put the sound a few ms
/// off for every frame (+4 ms); the median follows what most pictures show, and a real change
/// within 8 of them.
#[derive(Default)]
pub(super) struct Lags {
    last: std::collections::VecDeque<i64>,
    /// The time of the picture the last one is of.
    picture: Option<i64>,
}

impl Lags {
    /// One frame's: the time of the `picture` it shows, and its lag; `None`, there is nothing
    /// to go by: those before are let go too.
    pub(super) fn add(&mut self, picture: i64, lag: Option<i64>) {
        let Some(lag) = lag else {
            return self.clear();
        };
        if self.picture.replace(picture) == Some(picture) {
            return;
        }
        self.last.push_back(lag);
        if self.last.len() > 15 {
            self.last.pop_front();
        }
    }

    pub(super) fn clear(&mut self) {
        *self = Lags::default();
    }

    /// Their median, 100 ns.
    pub(super) fn middle(&self) -> Option<i64> {
        let mut lags: Vec<i64> = self.last.iter().copied().collect();
        lags.sort_unstable();
        lags.get(lags.len() / 2).copied()
    }
}

/// The input the program's sound is stamped by, of those `heard` (each with its level,
/// loudest first) that are `aired`: `lead` while it is on air and heard at any level, else
/// the loudest. One at no level (muted) leads only while nothing on air is heard: what it
/// says is not of the sound that goes out. (One that is on air and no longer wanted, while
/// the next source is waited for, stays.)
pub(super) fn lead_of(
    lead: Option<u32>,
    heard: &[(u32, f32)],
    aired: impl Fn(u32) -> bool,
) -> Option<u32> {
    let sounding = heard.iter().any(|h| h.1 > 0.0 && aired(h.0));
    let leads = |level: f32| level > 0.0 || !sounding;
    let level = |id: u32| heard.iter().find(|h| h.0 == id).map(|h| h.1);
    if let Some(l) = lead
        && aired(l)
        && level(l).is_none_or(leads)
    {
        return lead;
    }
    heard.iter().find(|h| aired(h.0) && leads(h.1)).map(|h| h.0)
}

///
/// While nothing on air plays there is no lag and no lateness to go by: stamped with none,
/// the silence began that much further on than the sound before it, and the sound after it
/// that much further back. What takes the count of samples for its clock (a recording, a
/// stream) then brought the sound to its place by 1 ms a second, though it was the same
/// source again with the same stamps.
#[derive(Default)]
pub(super) struct Stamp {
    /// The last sounding frame's (`None` before the first).
    last: Option<Stamped>,
}

/// How far from its picture the program's sound belongs (100 ns).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamped {
    /// Its lead input's lag alone.
    pub(super) lag: i64,
    /// All of it.
    pub(super) offset: i64,
}

impl Stamp {
    /// This frame's: `own`, what its sources say, while something on air `plays`; else that
    /// of the last frame in which something did.
    pub(super) fn step(&mut self, own: Stamped, plays: bool) -> Stamped {
        if plays {
            self.last = Some(own);
        }
        self.last.unwrap_or(own)
    }
}

/// How far from its picture an input's sound belongs (100 ns; below zero: before it): the
/// next sample's time `front` against that of its `picture`, on a lane of `latency_ms`.
/// `None`: no picture, or half a second apart or more, not one clock.
///
/// What its delays hold the sound back by is meant: it counts as that much later in the
/// source, or receivers and recordings that go by the timestamps put it back where it was.
/// Pictures held back carry their time moved likewise (`store`).
pub(super) fn lag_of(front: i64, latency_ms: u32, picture: i64) -> Option<i64> {
    let meant = i64::from(latency_ms.saturating_sub(SOUND_BUFFER_MS)) * 10_000;
    (picture != 0)
        .then_some(front + meant - picture)
        .filter(|d| d.abs() < 5_000_000)
}

/// The source's time of the next sample `lane` gives, `tail` being that of the end of the last
/// block pushed into it (100 ns).
pub(super) fn lane_front(lane: &Lane, tail: i64) -> i64 {
    tail - (lane.queued().as_nanos() / 100) as i64
}

/// `span`'s sound from `mixer` into `buf` (interleaved, `width` channels), after `skip`: in
/// pieces of a frame, each due when its frame was. (Taken at once, a stall's sound was the
/// largest block the lanes had to be ready for, for the next 10 to 20 s.)
pub(super) fn take_span(mixer: &Mixer, buf: &mut [f32], width: usize, span: &Span, skip: Skip) {
    use idn_open_protocol::audio::{block_due, block_due_said};
    let (width, own) = (width.max(1), span.own().max(1));
    let (quiet, sound) = buf.split_at_mut((skip.silent * width).min(buf.len()));
    quiet.fill(0.0);
    let mut let_go = skip.let_go.min(span.rate as usize * LET_GO_S);
    let mut left = let_go + sound.len() / width;
    let due = block_due_said();
    let mut piece = |to: &mut [f32]| {
        left -= to.len() / width;
        block_due(due.map(|d| d - span.time(left) * 100));
        mixer.fill(to);
    };
    if let_go > 0 {
        let mut nowhere = vec![0f32; own * width];
        while let_go > 0 {
            let n = let_go.min(own);
            piece(&mut nowhere[..n * width]);
            let_go -= n;
        }
    }
    for to in sound.chunks_mut(own * width) {
        piece(to);
    }
    block_due(due);
    // (In from the silence over 5 ms.)
    if skip.silent > 0 {
        let over = (span.rate as usize / 200).max(1);
        for (i, frame) in sound.chunks_mut(width).take(over).enumerate() {
            for v in frame {
                *v *= (i + 1) as f32 / over as f32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clock by hand: at each stall some frames are passed over. Every block, stamped from
    /// its own start, begins where the one before ended, whatever the stall and the rate; past
    /// a second, only what is said to be gone is missing.
    #[test]
    fn after_a_stall_each_sample_keeps_its_time() {
        for (num, den) in [(24, 1), (25, 1), (30_000, 1001), (30, 1), (60, 1)] {
            for stall_ms in [0u64, 100, 133, 300, 500, 700, 990, 1500, 4000] {
                let (mut k, mut sent, mut gone) = (0u64, 0u64, 0usize);
                // The end of the last block, 100 ns.
                let mut end = 0i64;
                for frame in 0..90 {
                    if frame == 40 {
                        k += stall_ms * num / den / 1000;
                    }
                    let s = Span::of(48_000, (num, den), k, sent);
                    let stamp = (k * den * 10_000_000 / num) as i64;
                    let start = stamp - s.early();
                    // (A sample is 208 units.)
                    assert!(
                        (start - end - s.time(s.gone)).abs() <= 420,
                        "{num}/{den}, {stall_ms} ms, frame {frame}: {end} then {start}"
                    );
                    assert!(s.extra <= 48_000 && (frame == 40 || s.extra == 0));
                    end = start + s.time(s.n);
                    sent += (s.gone + s.n) as u64;
                    gone += s.gone;
                    k += 1;
                }
                let over = stall_ms.saturating_sub(1000) as f64 * 48.0;
                assert!(
                    // (The frame's own share is in the second: up to a frame more is gone.)
                    (gone as f64 - over).abs() <= 2000.0,
                    "{gone}"
                );
            }
        }
    }

    /// The lag of an input of `pictures` a second in a program of `frames`, after each frame,
    /// 100 ns: its sound 35 ms behind a picture as that is first due, and going on evenly.
    fn lags(pictures: i64, frames: i64) -> Vec<i64> {
        const S: i64 = 10_000_000;
        let mut lags = Lags::default();
        (0..200)
            .map(|k| {
                let front = 100 * S + k * S / frames - 350_000;
                let picture = 100 * S + (k * pictures / frames) * S / pictures;
                lags.add(picture, lag_of(front, SOUND_BUFFER_MS, picture));
                lags.middle().unwrap()
            })
            .collect()
    }

    /// Each picture of a source shown for two frames: the sound is stamped the same with both,
    /// so each block begins where the one before ended.
    #[test]
    fn a_picture_shown_twice_moves_no_stamp() {
        for (pictures, frames) in [(30, 60), (25, 50), (60, 60)] {
            for (k, lag) in lags(pictures, frames).into_iter().enumerate() {
                assert!(
                    (lag + 350_000).abs() <= 1,
                    "{pictures} in {frames}, frame {k}: {lag}"
                );
            }
        }
        // 30 in 24: every frame shows a new picture, up to 25 ms after it was due, by turns.
        // There is no one lag, and the median goes to and fro between the middle two.
        let mut uneven = lags(30, 24).split_off(20);
        uneven.sort_unstable();
        uneven.dedup_by(|a, b| (*a - *b).abs() <= 2);
        assert_eq!(uneven.len(), 2, "{uneven:?}");
        assert!((uneven[0] + 350_000 - 83_333).abs() <= 2, "{uneven:?}");
        assert!((uneven[1] + 350_000 - 166_666).abs() <= 2, "{uneven:?}");
    }

    /// Without a new picture the lag stays; with nothing to go by it is forgotten, and the
    /// same picture counts again after.
    #[test]
    fn a_lag_stays_until_there_is_nothing_to_go_by() {
        let mut lags = Lags::default();
        lags.add(1, Some(-5));
        lags.add(1, Some(300));
        assert_eq!(lags.middle(), Some(-5));
        lags.add(1, None);
        assert_eq!(lags.middle(), None);
        lags.add(1, Some(7));
        assert_eq!(lags.middle(), Some(7));
    }

    /// The lead stays while it is on air and heard, however the levels change; a muted input
    /// never leads beside one that is heard, whatever led before, so a cut away and back
    /// leaves the same lead; alone, or with nothing heard, it does.
    #[test]
    fn a_muted_input_does_not_lead_beside_one_that_is_heard() {
        let all = |_: u32| true;
        // (Loudest first: the desk 2 is heard, the clip 1 is muted.)
        let scene = [(2, 1.0), (1, 0.0)];
        assert_eq!(lead_of(None, &scene, all), Some(2));
        assert_eq!(lead_of(Some(1), &scene, all), Some(2));
        assert_eq!(lead_of(Some(2), &scene, all), Some(2));
        // A level change that makes another the loudest moves nothing.
        assert_eq!(lead_of(Some(1), &[(2, 1.0), (1, 0.1)], all), Some(1));
        // Nothing heard: the first on air, and it stays.
        let quiet = [(1, 0.0), (2, 0.0)];
        assert_eq!(lead_of(None, &quiet, all), Some(1));
        assert_eq!(lead_of(Some(2), &quiet, all), Some(2));
        // The heard one not on air yet: the muted one meanwhile, then the heard one.
        assert_eq!(lead_of(None, &scene, |id| id == 1), Some(1));
        assert_eq!(lead_of(Some(1), &scene, all), Some(2));
        // On air still and no longer wanted, while the next is waited for: it stays.
        assert_eq!(lead_of(Some(3), &scene, |id| id == 3), Some(3));
        assert_eq!(lead_of(Some(3), &scene, |id| id != 3), Some(2));
        assert_eq!(lead_of(Some(3), &[], |_| false), None);
    }

    /// own count from its first sound on, and before anything has played what is known does.
    #[test]
    fn silence_keeps_the_stamps_of_the_sound_before_it() {
        let of = |lag, offset| Stamped { lag, offset };
        let (none, desk) = (of(0, 0), of(0, -53_300));
        let mut s = Stamp::default();
        assert_eq!(s.step(none, false), none);
        assert_eq!(s.step(desk, false), desk);
        assert_eq!(s.step(desk, true), desk);
        for _ in 0..1000 {
            assert_eq!(s.step(none, false), desk);
        }
        assert_eq!(s.step(desk, true), desk);
        // Another source, silent until its lane has filled.
        let cam = of(-350_000, -350_000);
        assert_eq!(s.step(cam, false), desk);
        assert_eq!(s.step(cam, true), cam);
        assert_eq!(s.step(none, false), cam);
        // One that sounds with no lag is stamped with none.
        assert_eq!(s.step(none, true), none);
    }

    /// A lane that kept its backlog gives it all; one that let some go has silence in its
    /// place, before what it still has.
    #[test]
    fn what_a_lane_let_go_is_silence_in_its_place() {
        const MS: i64 = 10_000;
        let normal = Span::of(48_000, (30, 1), 10, 16_000);
        assert_eq!((normal.n, normal.extra, normal.gone), (1600, 0, 0));
        // 12 frames (400 ms) passed over.
        let after = Span::of(48_000, (30, 1), 23, 17_600);
        assert_eq!((after.n, after.extra, after.gone), (20_800, 19_200, 0));
        assert_eq!(after.early(), 400 * MS);
        let skip = |let_go, silent| Skip { let_go, silent };
        let step = |span: &Span, front_ms: i64| {
            let mut p = Place::default();
            assert_eq!(p.step(Some(1000 * MS), &normal), skip(0, 0));
            // (The lane is at 1033.3 ms now.)
            p.step(Some(front_ms * MS), span)
        };
        assert_eq!(step(&after, 1033), skip(0, 0));
        assert_eq!(step(&after, 1040), skip(0, 0), "stamps that jitter");
        // 266.7 ms let go.
        let s = step(&after, 1300);
        assert!(s.let_go == 0 && s.silent.abs_diff(12_800) <= 1, "{s:?}");
        // Never more than was passed over.
        assert_eq!(step(&after, 9000), skip(0, 19_200));
        // Without a stall nothing is made up for.
        assert_eq!(step(&normal, 1300), skip(0, 0));
        // 1.5 s passed over: half a second and a frame is let go, less what the lane let go
        // itself.
        let long = Span::of(48_000, (30, 1), 56, 17_600);
        assert_eq!((long.n, long.extra, long.gone), (48_000, 46_400, 25_600));
        assert_eq!(step(&long, 1033), skip(25_600, 0));
        let s = step(&long, 1300);
        assert!(s.silent == 0 && s.let_go.abs_diff(12_800) <= 1, "{s:?}");
    }

    /// A stall's sound is taken a frame at a time: the lanes never see a larger block.
    #[test]
    fn a_stalls_sound_is_taken_in_frames() {
        let mixer = Mixer::new(48_000, 2, "span test");
        let lane = mixer.lane(&LaneConfig::default());
        let span = Span::of(48_000, (30, 1), 23, 17_600);
        let mut buf = vec![1f32; span.n * 2];
        take_span(&mixer, &mut buf, 2, &span, span.plain());
        assert_eq!(lane.stats().device_block, 1600);
        assert!(buf.iter().all(|v| *v == 0.0));
    }
}
