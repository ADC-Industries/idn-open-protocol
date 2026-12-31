//! What a playing card's callback fills its blocks from first, and what is counted of the
//! card there: its frames and when they were asked for (its clock), its block, how long a
//! block takes to be heard, and its errors.
//!
//! A block begins silent, and the sound engine's ends add to it.

use idn_open_protocol::ptp::mono_ns;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// The largest block is looked for in stretches of this length, in nanoseconds.
const BLOCK_OVER_NS: i64 = 10_000_000_000;

/// See the module's text. Shared by the card's thread and whoever asks for its state.
pub(crate) struct CardSide {
    name: String,
    rate: u32,
    channels: u16,
    /// Frames asked for so far, and when the last were (0: not yet).
    frames: AtomicU64,
    asked_mono: AtomicI64,
    heard_after_ns: AtomicI64,
    errors: AtomicU64,
    /// The largest block of the running stretch and of the one before, in frames, and when
    /// the running one began. (The card's thread alone writes these.)
    block: AtomicU32,
    block_before: AtomicU32,
    block_since: AtomicI64,
}

impl CardSide {
    /// For the card `name` of `channels` channels at `rate`.
    pub(crate) fn new(rate: u32, channels: u16, name: &str) -> Self {
        Self {
            name: name.to_owned(),
            rate,
            channels: channels.max(1),
            frames: AtomicU64::new(0),
            asked_mono: AtomicI64::new(0),
            heard_after_ns: AtomicI64::new(0),
            errors: AtomicU64::new(0),
            block: AtomicU32::new(0),
            block_before: AtomicU32::new(0),
            block_since: AtomicI64::new(0),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    pub(crate) fn channels(&self) -> u16 {
        self.channels
    }

    /// The card's next block, its channels side by side: silence, for the engine's ends to
    /// add to. On the card's thread.
    pub(crate) fn fill(&self, out: &mut [f32]) {
        out.fill(0.0);
        self.asked(out.len() / usize::from(self.channels), mono_ns());
    }

    /// The card asked for `frames` at `mono`.
    fn asked(&self, frames: usize, mono: i64) {
        let block = u32::try_from(frames).unwrap_or(u32::MAX);
        if mono - self.block_since.load(Ordering::Relaxed) >= BLOCK_OVER_NS {
            let before = self.block.swap(block, Ordering::Relaxed);
            self.block_before.store(before, Ordering::Relaxed);
            self.block_since.store(mono, Ordering::Relaxed);
        } else {
            self.block.fetch_max(block, Ordering::Relaxed);
        }
        // (The time before the count: [`CardSide::clock`] looks at the time twice.)
        self.asked_mono.store(mono, Ordering::Release);
        self.frames.fetch_add(frames as u64, Ordering::Release);
    }

    /// The card's clock as its calls show it: frames asked for, when the last were
    /// (`idn_open_protocol::ptp::mono_ns`), and its nominal rate. `None` before the first.
    pub(crate) fn clock(&self) -> Option<(u64, i64, u32)> {
        // (A call between the two looks is seen, and it is read again.)
        for _ in 0..4 {
            let at = self.asked_mono.load(Ordering::Acquire);
            let frames = self.frames.load(Ordering::Acquire);
            if at != 0 && self.asked_mono.load(Ordering::Acquire) == at {
                return Some((frames, at, self.rate));
            }
        }
        None
    }

    /// Frames asked for so far.
    pub(crate) fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// The largest block the card asked for in the last 10 to 20 seconds, in frames.
    pub(crate) fn block(&self) -> u32 {
        let before = self.block_before.load(Ordering::Relaxed);
        self.block.load(Ordering::Relaxed).max(before)
    }

    /// How long after the card asks for a block it is heard.
    pub(crate) fn set_output_delay(&self, delay: Duration) {
        let ns = i64::try_from(delay.as_nanos()).unwrap_or(i64::MAX);
        self.heard_after_ns.store(ns, Ordering::Relaxed);
    }

    /// The same as last told; zero until then.
    pub(crate) fn output_delay(&self) -> Duration {
        let ns = self.heard_after_ns.load(Ordering::Relaxed);
        Duration::from_nanos(ns.max(0) as u64)
    }

    /// The card told of an error.
    pub(crate) fn note_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// The errors it told of so far.
    pub(crate) fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A card's block begins silent, and its frames, their time, its block, its errors and
    /// its output delay are counted.
    #[test]
    fn a_cards_block_begins_silent_and_is_counted() {
        let card = CardSide::new(48_000, 2, "Test");
        assert_eq!((card.clock(), card.frames(), card.block()), (None, 0, 0));
        let mut out = vec![1.0f32; 2 * 256];
        card.fill(&mut out);
        assert!(out.iter().all(|x| *x == 0.0));
        let (frames, at, rate) = card.clock().expect("it was asked");
        assert_eq!((frames, rate), (256, 48_000));
        assert!(at > 0 && at <= mono_ns());
        card.note_error();
        card.set_output_delay(Duration::from_millis(7));
        assert_eq!(card.errors(), 1);
        assert_eq!(card.output_delay(), Duration::from_millis(7));
    }

    /// The block told is the largest of the last 10 to 20 seconds: a card that goes to a
    /// smaller one is followed.
    #[test]
    fn the_largest_block_is_forgotten_after_a_while() {
        let card = CardSide::new(48_000, 2, "Test");
        // (A stretch begins at the first block.)
        let mut at = 100 * BLOCK_OVER_NS;
        card.asked(1_024, at);
        for _ in 0..3 {
            at += BLOCK_OVER_NS / 2;
            card.asked(256, at);
        }
        assert_eq!(card.block(), 1_024);
        at += BLOCK_OVER_NS;
        card.asked(256, at);
        assert_eq!(card.block(), 256);
        assert_eq!(card.frames(), 1_024 + 4 * 256);
    }
}
