//! An input's own sound held back with the pictures its frame synchroniser holds (§S.2,
//! §S.28): a picture placed a whole number of frames after its own left up to two frames
//! after the sound it came with.
//!
//! How long is measured, not taken from the synchroniser's wait alone: the program's sound
//! waits too (the frame's share of samples, its lane's buffer), so most of a wait of one
//! frame is made up for already. Looked at with each new picture is how far the sound that
//! leaves with it is ahead of it by their source's own times; held back is the middle of
//! the last looks, never more than the synchroniser holds the pictures.

use super::*;

/// The looks the hold is taken from: half a second of pictures at 30 a second.
const LOOKS: usize = 15;

/// A hold this near to what is wanted stays as it is, ms: each change is a crossfade.
const NEAR_MS: f32 = 5.0;

/// The most sound is held back for the frame synchroniser, ms.
pub(super) const SYNC_SOUND_MOST: u32 = 500;

/// The last looks, and the hold taken from them.
#[derive(Default)]
struct Looks {
    /// How far the sound was ahead, and how long the picture had been held, ms.
    ahead: [f32; LOOKS],
    waited: [f32; LOOKS],
    /// Looks so far (up to all of them), and where the next one goes.
    n: usize,
    at: usize,
    hold_ms: f32,
}

impl Looks {
    /// One more look; the hold from now on, ms.
    fn look(&mut self, ahead: f32, waited: f32) -> f32 {
        (self.ahead[self.at], self.waited[self.at]) = (ahead, waited);
        self.at = (self.at + 1) % LOOKS;
        self.n = (self.n + 1).min(LOOKS);
        if self.n == LOOKS {
            let most = median(self.waited).clamp(0.0, SYNC_SOUND_MOST as f32);
            let want = median(self.ahead).clamp(0.0, most);
            if (want - self.hold_ms).abs() > NEAR_MS {
                self.hold_ms = want;
            }
        }
        self.hold_ms
    }
}

fn median(mut v: [f32; LOOKS]) -> f32 {
    v.sort_unstable_by(f32::total_cmp);
    v[LOOKS / 2]
}

/// What is looked at with a new picture.
struct Seen {
    /// The end of the last sound that came and the picture shown, as their source stamps
    /// them (100 ns).
    came: i64,
    picture: i64,
    /// What the lane of its sound into the program holds, but for what the input's delays
    /// ask for, ms (`None`: it has none playing).
    queued_ms: Option<f32>,
    /// How long the synchroniser held the picture, ms.
    waited_ms: f32,
    /// What its source, a desk, has its sound late beyond its delays, ms.
    short_ms: f32,
    /// A frame's length, ms.
    frame_ms: f32,
}

/// An input's looks: for the lanes of its sound, and for its own recording, which takes the
/// sound as it comes.
#[derive(Default)]
pub(super) struct SyncSound {
    picture: i64,
    /// What a lane of its sound holds, smoothed: kept for when it has none.
    queued_ms: Option<f32>,
    lanes: Looks,
    iso: Looks,
}

impl SyncSound {
    /// The holds from now on, ms: of its lanes, and of its own recording.
    fn look(&mut self, s: &Seen) -> (f32, f32) {
        let holds = (self.lanes.hold_ms, self.iso.hold_ms);
        // Without a new picture (its source stopped, or is slower) there is nothing to see.
        if s.came == 0 || s.picture == 0 || s.picture == self.picture {
            return holds;
        }
        self.picture = s.picture;
        if let Some(q) = s.queued_ms {
            let was = self.queued_ms.unwrap_or(q);
            self.queued_ms = Some(was + (q - was) * 0.1);
        }
        let ahead = (s.came - s.picture) as f32 / 10_000.0 - s.short_ms;
        // Half a second apart or more: not one clock.
        if ahead.abs() >= 500.0 {
            return holds;
        }
        // (Without a lane: as much as one holds from its start.)
        let queued = s
            .queued_ms
            .or(self.queued_ms)
            .unwrap_or(s.frame_ms + SOUND_BUFFER_MS as f32);
        (
            self.lanes.look(ahead - queued, s.waited_ms),
            self.iso.look(ahead - s.frame_ms, s.waited_ms),
        )
    }
}

/// Looks at each input whose frame synchroniser is at work, and sets how long its sound is
/// held back for it: by the frame clock, before the frame's sound is taken.
pub(super) fn hold_sound_with_pictures(inputs: &BTreeMap<u32, Arc<Slot>>, frame_ms: f32) {
    for slot in inputs.values() {
        let s = &slot.sound;
        let mut sync = s.sync.lock_ok();
        if !sync_works(slot) {
            if sync.picture != 0 {
                *sync = SyncSound::default();
                s.sync_held_us.store(0, Ordering::Relaxed);
                slot.rec.sync_held_us.store(0, Ordering::Relaxed);
            }
            continue;
        }
        let delays = input_lined_up(slot);
        let (came, queued_ms) = {
            // (Pushed and noted with the lane held: the two belong together.)
            let lane = s.lane.lock_ok();
            let queued = lane.as_ref().filter(|l| l.is_playing()).map(|l| {
                let delay = (sound_latency_ms(slot) - SOUND_BUFFER_MS) as f32;
                l.queued().as_secs_f32() * 1000.0 - delay
            });
            (s.came_to.load(Ordering::Relaxed), queued)
        };
        let (lanes, iso) = sync.look(&Seen {
            came,
            picture: s.picture_ts.load(Ordering::Relaxed),
            queued_ms,
            waited_ms: slot.pics.sync_us.load(Ordering::Relaxed) as f32 / 1000.0,
            short_ms: delays.short_ms,
            frame_ms,
        });
        s.sync_held_us
            .store((lanes * 1000.0) as u32, Ordering::Relaxed);
        slot.rec
            .sync_held_us
            .store((iso * 1000.0) as u32, Ordering::Relaxed);
    }
}

/// Sound held back for the frame synchroniser, every channel alike: a change crossfades
/// ([`HoldLine`]).
#[derive(Default)]
pub(super) struct HeldBack {
    lines: Vec<HoldLine>,
    out: Vec<Vec<f32>>,
}

impl HeldBack {
    /// The next block, `ms` later.
    pub(super) fn run(&mut self, channels: &[Vec<f32>], ms: f32, rate: u32) -> &[Vec<f32>] {
        self.lines.resize_with(channels.len(), HoldLine::default);
        self.out.resize_with(channels.len(), Vec::new);
        for ((line, out), c) in self.lines.iter_mut().zip(&mut self.out).zip(channels) {
            out.clear();
            out.extend_from_slice(c);
            line.run_within(out.iter_mut(), ms, SYNC_SOUND_MOST, rate);
        }
        &self.out
    }

    /// Nothing from before.
    pub(super) fn clear(&mut self) {
        if !self.lines.is_empty() {
            *self = HeldBack::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;
    const FRAME: f32 = 100.0 / 3.0;

    /// The `k`th picture's look: `ahead` ms from it to the end of the sound that came, the
    /// picture held `waited` ms, a lane holding `queued`.
    fn seen(k: i64, ahead: i64, waited: f32, queued: Option<f32>) -> Seen {
        let picture = (1000 + k * 33) * MS;
        Seen {
            came: picture + ahead * MS,
            picture,
            queued_ms: queued,
            waited_ms: waited,
            short_ms: 0.0,
            frame_ms: FRAME,
        }
    }

    /// The sound is held back by what it leaves ahead of its picture, once half a second of
    /// pictures says so, and stays there while the looks move a little.
    #[test]
    fn sound_is_held_by_what_it_leaves_ahead() {
        let mut s = SyncSound::default();
        for k in 0..14 {
            assert_eq!(s.look(&seen(k, 80, 60.0, Some(45.0))), (0.0, 0.0), "{k}");
        }
        let (lanes, iso) = s.look(&seen(14, 80, 60.0, Some(45.0)));
        assert!((lanes - 35.0).abs() < 0.01, "{lanes}");
        assert!((iso - (80.0 - FRAME)).abs() < 0.01, "{iso}");
        for k in 15..60 {
            let ahead = 80 + k % 4;
            assert_eq!(s.look(&seen(k, ahead, 60.0, Some(45.0))).0, lanes);
        }
        // Shown a frame later: the sound follows once most looks say so. One look alone
        // doesn't move it.
        assert_eq!(s.look(&seen(60, 113, 93.0, Some(45.0))).0, lanes);
        for k in 61..80 {
            s.look(&seen(k, 113, 93.0, Some(45.0)));
        }
        assert!((s.lanes.hold_ms - 68.0).abs() < 0.01);
        // Its lane gone: what it held is still counted.
        for k in 80..100 {
            s.look(&seen(k, 113, 93.0, None));
        }
        assert!((s.lanes.hold_ms - 68.0).abs() < 0.01);
    }

    /// Never held longer than the pictures are, nor sound that is behind; and nothing is
    /// learnt from a picture that stays or from times that aren't one clock's.
    #[test]
    fn sound_is_never_held_longer_than_the_pictures() {
        let hold = |ahead, waited| {
            let mut s = SyncSound::default();
            (0..20).fold(0.0, |_, k| s.look(&seen(k, ahead, waited, Some(45.0))).0)
        };
        assert_eq!(hold(120, 30.0), 30.0);
        assert_eq!(hold(30, 30.0), 0.0);
        assert_eq!(hold(4000, 30.0), 0.0);
        let mut s = SyncSound::default();
        for more in 0..40 {
            let mut still = seen(1, 80, 60.0, Some(45.0));
            still.came += more * 33 * MS;
            assert_eq!(s.look(&still), (0.0, 0.0));
        }
        // What a desk has its sound late already comes off.
        let mut s = SyncSound::default();
        for k in 0..20 {
            let late = Seen {
                short_ms: 20.0,
                ..seen(k, 80, 60.0, Some(45.0))
            };
            s.look(&late);
        }
        assert!((s.lanes.hold_ms - 15.0).abs() < 0.01);
    }

    /// Held back on every channel alike; a hold that comes while it plays puts in the sound
    /// before, not silence, and goes again without a step.
    #[test]
    fn a_hold_that_comes_and_goes_leaves_no_gap() {
        let mut held = HeldBack::default();
        let mut at = 0;
        let mut run = |ms: f32, blocks: usize| {
            let mut out = Vec::new();
            for _ in 0..blocks {
                let x: Vec<f32> = (at..at + 480).map(|i| i as f32).collect();
                at += 480;
                let y = held.run(&[x.clone(), x], ms, 48_000);
                assert_eq!(y[0], y[1]);
                out.extend_from_slice(&y[0]);
            }
            (out, at)
        };
        let (x, _) = run(0.0, 20);
        assert_eq!((x[0], x[9599]), (0.0, 9599.0));
        for ms in [40.0, 0.0] {
            let (x, at) = run(ms, 3);
            for w in x.windows(2) {
                assert!((w[1] - w[0]).abs() <= 1920.0 / 480.0 + 1.1, "{w:?}");
            }
            assert_eq!(x.last(), Some(&((at - 1) as f32 - ms * 48.0)));
        }
    }
}
