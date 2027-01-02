//! How much of an input's sound's wait is for the pictures its frame synchroniser holds (§S.2,
//! §S.28), for the state (`frame_sync_sound_ms`). The sound itself is placed with its picture
//! by its numbers ([`TimedPlan`]), whatever is said here.
//!
//! It is measured, not taken from the synchroniser's wait alone: sound waits anyway (a frame's
//! share, its source's buffer), so most of a wait of one frame is made up for already. Looked
//! at with each new picture is how far the sound that came is ahead of it by their source's
//! own times; what is said is the middle of the last looks, never more than the synchroniser
//! holds the pictures.

use super::*;

/// The looks the hold is taken from: half a second of pictures at 30 a second.
const LOOKS: usize = 15;

/// A hold this near to what the looks say stays as it is, ms.
const NEAR_MS: f32 = 5.0;

/// The most that is said, ms.
const HOLD_MOST_MS: f32 = 500.0;

/// What sound waits for its source's network anyway, beside a frame's share, ms.
const WAITS_MS: f32 = 10.0;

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
            let most = median(self.waited).clamp(0.0, HOLD_MOST_MS);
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
    /// How long the synchroniser held the picture, ms.
    waited_ms: f32,
    /// What its source, a desk, has its sound late beyond its delays, ms.
    short_ms: f32,
    /// A frame's length, ms.
    frame_ms: f32,
}

/// An input's looks.
#[derive(Default)]
pub(super) struct SyncSound {
    picture: i64,
    looks: Looks,
}

impl SyncSound {
    /// The hold from now on, ms.
    fn look(&mut self, s: &Seen) -> f32 {
        // Without a new picture (its source stopped, or is slower) there is nothing to see.
        if s.came == 0 || s.picture == 0 || s.picture == self.picture {
            return self.looks.hold_ms;
        }
        self.picture = s.picture;
        let ahead = (s.came - s.picture) as f32 / 10_000.0 - s.short_ms;
        // Half a second apart or more: not one clock.
        if ahead.abs() >= 500.0 {
            return self.looks.hold_ms;
        }
        let anyway = s.frame_ms + WAITS_MS;
        self.looks.look(ahead - anyway, s.waited_ms)
    }
}

/// Looks at each input whose frame synchroniser is at work, and notes how much of its sound's
/// wait is for that: by the frame clock, each frame, by the frame's own `delays`.
pub(super) fn note_sound_held(delays: &Delays, inputs: &BTreeMap<u32, Arc<Slot>>, frame_ms: f32) {
    for (&id, slot) in inputs {
        let s = &slot.sound;
        let mut sync = s.sync.lock_ok();
        if !sync_works(slot) {
            if sync.picture != 0 {
                *sync = SyncSound::default();
                s.sync_held_us.store(0, Ordering::Relaxed);
            }
            continue;
        }
        let hold = sync.look(&Seen {
            came: s.came_to.load(Ordering::Relaxed),
            picture: delays.time(id),
            // (That picture's own wait, not the last one's that came.)
            waited_ms: delays.wait_us(id) as f32 / 1000.0,
            short_ms: input_lined_up(slot).short_ms,
            frame_ms,
        });
        s.sync_held_us
            .store((hold * 1000.0) as u32, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;
    const FRAME: f32 = 100.0 / 3.0;

    /// The `k`th picture's look: `ahead` ms from it to the end of the sound that came beside
    /// what the sound waits anyway, the picture held `waited` ms.
    fn seen(k: i64, ahead: i64, waited: f32) -> Seen {
        let picture = (1000 + k * 33) * MS;
        Seen {
            came: picture + ahead * MS + ((FRAME + WAITS_MS) * MS as f32) as i64,
            picture,
            waited_ms: waited,
            short_ms: 0.0,
            frame_ms: FRAME,
        }
    }

    fn near(hold: f32, want: f32) -> bool {
        (hold - want).abs() < 0.01
    }

    /// The hold is what the sound is ahead of its picture, once half a second of pictures says
    /// so, and stays there while the looks move a little.
    #[test]
    fn the_hold_is_what_the_sound_is_ahead() {
        let mut s = SyncSound::default();
        for k in 0..14 {
            assert_eq!(s.look(&seen(k, 35, 60.0)), 0.0, "{k}");
        }
        let hold = s.look(&seen(14, 35, 60.0));
        assert!(near(hold, 35.0), "{hold}");
        for k in 15..60 {
            assert_eq!(s.look(&seen(k, 35 + k % 4, 60.0)), hold);
        }
        // Shown a frame later: it follows once most looks say so. One look alone doesn't
        // move it.
        assert_eq!(s.look(&seen(60, 68, 93.0)), hold);
        for k in 61..80 {
            s.look(&seen(k, 68, 93.0));
        }
        assert!(near(s.looks.hold_ms, 68.0));
    }

    /// Never longer than the pictures are held, nor for sound that is behind; and nothing is
    /// learnt from a picture that stays or from times that aren't one clock's.
    #[test]
    fn the_hold_is_never_longer_than_the_pictures() {
        let hold = |ahead, waited| {
            let mut s = SyncSound::default();
            (0..20).fold(0.0, |_, k| s.look(&seen(k, ahead, waited)))
        };
        assert_eq!(hold(75, 30.0), 30.0);
        assert_eq!(hold(-15, 30.0), 0.0);
        assert_eq!(hold(4000, 30.0), 0.0);
        let mut s = SyncSound::default();
        for more in 0..40 {
            let mut still = seen(1, 35, 60.0);
            still.came += more * 33 * MS;
            assert_eq!(s.look(&still), 0.0);
        }
        // What a desk has its sound late already comes off.
        let mut s = SyncSound::default();
        for k in 0..20 {
            let late = Seen {
                short_ms: 20.0,
                ..seen(k, 35, 60.0)
            };
            s.look(&late);
        }
        assert!(near(s.looks.hold_ms, 15.0));
    }
}
