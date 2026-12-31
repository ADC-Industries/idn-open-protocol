//! Which of a transmitter's channels a block holds.
//!
//! A receiver asks a transmitter only for the channels that are routed to it. So a route
//! that is added or removed changes how many channels each block has and where in it they
//! lie, while the sound of those that stay goes on. What keeps sound by its channel goes by
//! the transmitter's number of it, not by its place in the block.

use crate::timed_recv::smooth;
use idn_sound::play::Player;
use idn_sound::time::samples_up;

/// How long what is no longer played takes to fade out, and what is new on an input or an
/// output to fade in, in nanoseconds.
pub(crate) const FADE_NS: i64 = 2_500_000;

/// The channels of a block, and which of the transmitter's they are. (Made from the rows
/// alone where a block holds all of them, in their order.)
#[derive(Clone, Copy, Debug)]
pub struct Channels<'a> {
    /// The sound of each, all of one length.
    pub rows: &'a [Vec<f32>],
    /// The transmitter's number of each (from 0); `None`: all of them, in order.
    pub numbers: Option<&'a [u16]>,
}

impl<'a> From<&'a [Vec<f32>]> for Channels<'a> {
    fn from(rows: &'a [Vec<f32>]) -> Self {
        Self {
            rows,
            numbers: None,
        }
    }
}

impl<'a> From<&'a Vec<Vec<f32>>> for Channels<'a> {
    fn from(rows: &'a Vec<Vec<f32>>) -> Self {
        Self::from(rows.as_slice())
    }
}

impl<'a, const N: usize> From<&'a [Vec<f32>; N]> for Channels<'a> {
    fn from(rows: &'a [Vec<f32>; N]) -> Self {
        Self::from(rows.as_slice())
    }
}

/// The transmitter's numbers of the channels a source's blocks hold, as last seen.
#[derive(Debug, Default)]
pub(crate) struct Numbers(Vec<u16>);

impl Numbers {
    /// Those of a source's first block.
    pub(crate) fn of(channels: Channels<'_>) -> Self {
        Self(Self::told(channels).collect())
    }

    fn told(channels: Channels<'_>) -> impl Iterator<Item = u16> {
        let count = channels.rows.len();
        // (More rows than numbers: those are no channel anybody named.)
        (0..count).map(move |c| match channels.numbers {
            Some(numbers) => numbers.get(c).copied().unwrap_or(u16::MAX),
            None => c.min(usize::from(u16::MAX)) as u16,
        })
    }

    /// Follows the source's next block. `None`: its channels are those of the block before.
    /// Else which of the channels before each of them is now (`None`: it is new). Takes
    /// memory only then.
    pub(crate) fn follow(&mut self, channels: Channels<'_>) -> Option<Vec<Option<usize>>> {
        if Self::told(channels).eq(self.0.iter().copied()) {
            return None;
        }
        let before = std::mem::replace(self, Self::of(channels));
        let was = |now: &u16| before.0.iter().position(|was| was == now);
        Some(self.0.iter().map(was).collect())
    }
}

/// One playing end takes over from another on the same outputs, because the source's
/// channels have changed ([`Player::go_on_from`]). For that long both play, and are given
/// here after each block.
///
/// An output whose channel stays is the new end's alone from the first sample on, and
/// unbroken. On one that gets another channel the old sound goes on until the new one has
/// begun, and then the one fades into the other. (On an output the old end had not, the
/// new sound fades in by itself: [`idn_sound::conceal`].)
#[derive(Debug, Default)]
pub(crate) struct TakeOver {
    /// The new end went on where the old one was. Else it plays another source, and the
    /// old one only fades out.
    goes_on: bool,
    /// The fade waits for the new sound to begin.
    waits: bool,
    /// How many samples of the fade are done, of how many.
    done: usize,
    whole: usize,
}

impl TakeOver {
    /// The new end's first block comes next, on outputs of `rate`.
    pub(crate) fn begin(goes_on: bool, rate: u32) -> Self {
        Self {
            goes_on,
            waits: goes_on,
            done: 0,
            whole: samples_up(FADE_NS, rate).max(1) as usize,
        }
    }

    /// Whether the old end is done with.
    pub(crate) fn is_over(&self) -> bool {
        self.done >= self.whole
    }

    /// The old end is not to play any more.
    pub(crate) fn end(&mut self) {
        self.done = self.whole;
    }

    /// Before the two play a block. `hurry`: another end waits to take over.
    pub(crate) fn look(&mut self, new: &Player, old: &Player, hurry: bool) {
        let both = new.channels().min(old.channels());
        let ready = |c| new.shares(c, old, c) || new.begun(c);
        self.waits = self.waits && !hurry && !(0..both).all(ready);
    }

    fn fade(&self, i: usize) -> f32 {
        if self.waits {
            0.0
        } else {
            smooth(self.done.saturating_add(i + 1), self.whole)
        }
    }

    /// Adds the old end's `rows` to `mix`, `channels` channels side by side.
    pub(crate) fn add_old(
        &self,
        (new, old): (&Player, &Player),
        rows: &[Vec<f32>],
        mix: &mut [f32],
        channels: usize,
    ) {
        for (c, row) in rows.iter().enumerate().take(channels) {
            if self.goes_on && new.shares(c, old, c) {
                continue;
            }
            for (i, (frame, x)) in mix.chunks_exact_mut(channels).zip(row).enumerate() {
                frame[c] += x * (1.0 - self.fade(i));
            }
        }
    }

    /// Adds the new end's `rows` to `mix`.
    pub(crate) fn add_new(
        &self,
        (new, old): (&Player, &Player),
        rows: &[Vec<f32>],
        mix: &mut [f32],
        channels: usize,
    ) {
        for (c, row) in rows.iter().enumerate().take(channels) {
            let fades = self.goes_on && c < old.channels() && !new.shares(c, old, c);
            for (i, (frame, x)) in mix.chunks_exact_mut(channels).zip(row).enumerate() {
                frame[c] += if fades { x * self.fade(i) } else { *x };
            }
        }
    }

    /// Both have played `frames` samples.
    pub(crate) fn played(&mut self, frames: usize) {
        if !self.waits {
            self.done = self.done.saturating_add(frames).min(self.whole);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block's channels are found again by their numbers, wherever they lie in it.
    #[test]
    fn channels_are_followed_by_their_numbers() {
        let rows = vec![vec![0.0f32; 4]; 3];
        let of = |count: usize, numbers| Channels {
            rows: &rows[..count],
            numbers,
        };
        let mut held = Numbers::of(of(2, Some(&[0, 1])));
        assert_eq!(held.follow(of(2, Some(&[0, 1]))), None);
        assert_eq!(held.follow(of(2, None)), None, "all of them, in order");
        assert_eq!(
            held.follow(of(3, Some(&[0, 1, 5]))),
            Some(vec![Some(0), Some(1), None])
        );
        assert_eq!(held.follow(of(1, Some(&[1]))), Some(vec![Some(1)]));
        // As many as before, but another one.
        assert_eq!(held.follow(of(1, Some(&[5]))), Some(vec![None]));
        assert_eq!(held.follow(of(1, Some(&[5]))), None);
    }
}
