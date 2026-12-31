//! One delay for a source's picture and sound (idn-display.md §D.8): the rule is the
//! sound engine's ([`idn_sound::together`]), the same on every display. Here is what a wall
//! of screens is told of this screen's sound, and the rule's tests on pretend time with
//! this display's queue for its refreshes.

use idn_open_protocol::sync::SyncSound;
use idn_sound::delay::{Delay, Part};
use idn_sound::time::Ns;
pub use idn_sound::together::{Settings, Stamps, Together, Waits};
use std::time::Duration;

use crate::receive::Hold;

#[cfg(test)]
mod tests;

/// The longest a moment may lie ahead to be one (a clock's step otherwise), in nanoseconds.
pub const MOST_AHEAD_NS: Ns = 10_000_000_000;

/// How long after it was taken a block of a wall's sound is to be heard, in nanoseconds,
/// from the moment the wall gave it. `said`: as both say it by the site's clock, where that
/// is believed; else by this machine's timeline: the moment is `at`, and the block was taken
/// at `taken` on it. `None`: not known, or far out of range (a clock's step), and the delay
/// stays as it is.
pub fn wall_delay(said: Option<Ns>, at: Ns, taken: Option<Ns>) -> Option<i64> {
    let delay = said.or_else(|| taken.map(|taken| at - taken))?;
    // (A little under nothing: a source ahead by more than the wall's delay, heard at once.)
    let near = (-MOST_AHEAD_NS..=MOST_AHEAD_NS).contains(&delay);
    near.then_some(delay.max(0) as i64)
}

/// What a wall of screens is told of this screen's sound, which needs `need`. The wall
/// measures by itself how old the sound is when it comes, so the source's and the
/// network's parts are left out here. `hold`: whether the wall waits for the sound, and
/// how much longer at most.
pub fn for_the_wall(need: &Delay, hold: Hold) -> SyncSound {
    let there = need.part(Part::Source) + need.part(Part::Network) + need.part(Part::Together);
    let card = (need.total_ns() - there).max(0);
    SyncSound {
        card: Duration::from_nanos(card as u64),
        hold_pictures: hold.on,
        hold_max: hold.max,
    }
}
