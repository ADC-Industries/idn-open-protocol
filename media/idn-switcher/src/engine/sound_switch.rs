//! The stream's sound going from one source to another (§S.6) without a gap: what plays goes
//! on until the new source's sound has been there for a moment, then the two crossfade, at one
//! sample for everything that comes and goes. (A new lane is silent until it has heard its
//! source and filled, and the old one was let go at once: 60 to 150 ms of silence.)

use super::*;

/// How long a new source has played before it is taken, ms (two frames at least): a lane
/// that runs dry does so in its first blocks.
pub(super) const SETTLED_MS: f32 = 40.0;

/// How long the sources' crossfade is, as a part of a second (10 ms).
pub(super) const FADE_PART: u32 = 100;

/// An input whose last sound came longer ago than this brings none: not waited for.
const COMES: i64 = 300_000_000;

/// The longest wait for a new source unless `IDN_SWITCHER_SOUND_WAIT_MS` says otherwise, and
/// the most it may say, ms.
const WAIT_MS: f32 = 500.0;
const WAIT_MOST: f32 = 5000.0;

/// How long a sound card that goes is waited for, to be off the air before it is closed: a
/// little over the longest a new source may be waited for, its delays included.
#[cfg(feature = "card")]
pub(super) const CARD_LEAVES: Duration = Duration::from_secs(10);

/// The longest wait for a new source, ms, beside the delay it is held back by (0: none, it is
/// taken at once).
pub(super) fn sound_wait_ms() -> f32 {
    idn_common::switches::value("IDN_SWITCHER_SOUND_WAIT_MS")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map_or(WAIT_MS, |v| v.clamp(0.0, WAIT_MOST))
}

/// Whether sound came from an input lately.
pub(super) fn brings_sound(slot: &Slot) -> bool {
    let at = slot.sound.came_mono.load(Ordering::Relaxed);
    at != 0 && idn_open_protocol::ptp::mono_ns() - at < COMES
}

/// What the stream's sound is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Part {
    /// An input's own sound.
    Input(u32),
    /// What is routed to the program's pair (a desk's mix).
    Routed,
    /// The sound card.
    Card,
}

/// The parts the stream's sound is made of now, and those waited for.
#[derive(Default)]
pub(super) struct OnAir {
    parts: Vec<Part>,
    /// What is to play once it is ready, and for how long it has been waited for, ms.
    coming: Option<(Vec<Part>, f32)>,
}

impl OnAir {
    pub(super) fn has(&self, p: Part) -> bool {
        self.parts.contains(&p)
    }

    pub(super) fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Whether something is waited for.
    pub(super) fn waits(&self) -> bool {
        self.coming.is_some()
    }

    /// A frame of `frame_ms` in which `want` is to play: on air from this frame on if all of
    /// it that is new is `ready`, if nothing on air is `sounding` (there is nothing to keep),
    /// or after `most_ms`. Gives what was on air before when that changes.
    pub(super) fn step(
        &mut self,
        want: &[Part],
        (frame_ms, most_ms): (f32, f32),
        sounding: bool,
        ready: impl Fn(Part) -> bool,
    ) -> Option<Vec<Part>> {
        let same = |a: &[Part], b: &[Part]| a.len() == b.len() && a.iter().all(|p| b.contains(p));
        if same(want, &self.parts) {
            self.coming = None;
            return None;
        }
        let waited = match &self.coming {
            Some((w, ms)) if same(w, want) => ms + frame_ms,
            _ => 0.0,
        };
        let here = want
            .iter()
            .filter(|p| !self.parts.contains(p))
            .all(|&p| ready(p));
        if sounding && !here && waited < most_ms {
            self.coming = Some((want.to_vec(), waited));
            return None;
        }
        self.coming = None;
        Some(std::mem::replace(&mut self.parts, want.to_vec()))
    }
}

/// Adds one part's frame `x` (left and right in turn) to `mix`, on air before it (`was`) and
/// from it on (`is`): what comes fades in and what goes fades out over the first `over`
/// samples of each side.
pub(super) fn add_part(mix: &mut [f32], x: &[f32], (was, is): (bool, bool), over: usize) {
    let over = over.min(mix.len() / 2).max(1) as f32;
    if !was && !is {
        return;
    }
    for (i, (m, v)) in mix.iter_mut().zip(x).enumerate() {
        let up = ((i / 2 + 1) as f32 / over).min(1.0);
        *m += match (was, is) {
            (true, true) => *v,
            (false, _) => v * up,
            (true, false) => v * (1.0 - up),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Part = Part::Input(1);
    const B: Part = Part::Input(2);
    const FRAME: (f32, f32) = (40.0, 500.0);

    /// What plays goes on until the new source is ready; both change in the same frame.
    #[test]
    fn the_old_source_plays_until_the_new_one_is_ready() {
        let mut air = OnAir::default();
        // Nothing plays yet: nothing to keep.
        assert_eq!(air.step(&[A], FRAME, false, |_| false), Some(vec![]));
        assert_eq!(air.step(&[A], FRAME, true, |_| true), None);
        for _ in 0..3 {
            assert_eq!(air.step(&[B], FRAME, true, |_| false), None);
            assert!(air.has(A) && !air.has(B) && air.waits());
        }
        assert_eq!(air.step(&[B], FRAME, true, |p| p == B), Some(vec![A]));
        assert!(air.has(B) && !air.has(A) && !air.waits());
        // One that stays isn't waited for, nor one that only goes.
        let both = [B, Part::Routed];
        assert_eq!(
            air.step(&both, FRAME, true, |p| p == Part::Routed),
            Some(vec![B])
        );
        assert_eq!(air.step(&[B], FRAME, true, |_| false), Some(both.to_vec()));
        assert_eq!(air.step(&[], FRAME, true, |_| false), Some(vec![B]));
    }

    /// A source that never comes is waited for so long, one asked for anew from then on; a
    /// change taken back leaves all as it was; without a wait it changes at once.
    #[test]
    fn the_wait_for_a_source_ends() {
        let on_a = || {
            let mut air = OnAir::default();
            air.step(&[A], FRAME, false, |_| false);
            air
        };
        let mut air = on_a();
        let frames = |air: &mut OnAir, want: Part| {
            (1..100)
                .find(|_| air.step(&[want], FRAME, true, |_| false).is_some())
                .unwrap()
        };
        assert_eq!(frames(&mut air, B), 14);
        let mut air = on_a();
        for _ in 0..10 {
            air.step(&[B], FRAME, true, |_| false);
        }
        assert_eq!(frames(&mut air, Part::Card), 14);
        let mut air = on_a();
        air.step(&[B], FRAME, true, |_| false);
        assert_eq!(air.step(&[A], FRAME, true, |_| false), None);
        assert!(air.has(A) && !air.waits());
        assert!(
            air.step(&[B], (40.0, 0.0), true, |_| false).is_some(),
            "no wait"
        );
        // What plays has gone silent: nothing to keep.
        let mut air = on_a();
        assert!(air.step(&[B], FRAME, false, |_| false).is_some());
    }

    /// The crossfade is over in 10 ms, both sources at the same samples: two alike add up to
    /// themselves throughout.
    #[test]
    fn sources_crossfade_at_the_same_samples() {
        let x = vec![0.5f32; 3200];
        let mut mix = vec![0.0; 3200];
        add_part(&mut mix, &x, (true, false), 480);
        assert!(mix[0] > 0.49 && mix[1] == mix[0] && mix[959] == 0.0 && mix[3199] == 0.0);
        add_part(&mut mix, &x, (false, true), 480);
        assert!(mix.iter().all(|v| (v - 0.5).abs() < 1e-6));
        add_part(&mut mix, &x, (false, false), 480);
        assert!((mix[100] - 0.5).abs() < 1e-6);
        let mut mix = vec![0.0; 3200];
        add_part(&mut mix, &x, (true, true), 480);
        assert_eq!(mix, x);
        // A frame shorter than the crossfade: over in the frame.
        let mut mix = vec![0.0; 200];
        add_part(&mut mix, &x, (true, false), 480);
        assert_eq!(mix[199], 0.0);
    }
}
