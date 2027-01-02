//! The room on top of what a path is known and found to need ([`Part::Safety`]).
//!
//! What is learned follows what comes late again and again. A single block that comes later
//! than all before it is not in it, and on a way that is long or uneven such a block comes
//! later by more than on a short one. So the room is a share of the delay this connection
//! itself needs, and never less than a fixed least:
//!
//! - What the source said it added before ([`Part::Source`]) is not counted: it makes no block
//!   late here, and along a chain of programs each would add a share for all those before it.
//! - It is a share of the delay **without** the room, worked out from that each time. What
//!   it gives is in no figure it is worked out from, so it can't grow by itself.
//! - It keeps no state and takes no steps of its own: it is another only when the need is,
//!   and whoever plays the path moves to both at once ([`Held`](crate::delay::Held)).
//! - A wait that is set by hand is kept: with a fixed one only the least is added, and with a
//!   ceiling what is waited for the network and the share are no more than it together.

use crate::delay::{Delay, NetWait, Part};

/// How much room a path's sound is given on top of what it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Safety {
    /// At least this, in nanoseconds.
    pub least_ns: i64,
    /// This share of the delay this connection itself needs, in hundredths, where that is more; 0: the least
    /// alone. More than [`Safety::MOST_PCT`] counts as that, and it is never more than
    /// [`Safety::MOST_NS`].
    pub share_pct: u32,
}

impl Default for Safety {
    fn default() -> Self {
        Self {
            least_ns: 300_000,
            share_pct: Self::USUAL_PCT,
        }
    }
}

impl Safety {
    /// The share where nothing is set, in hundredths.
    pub const USUAL_PCT: u32 = 5;
    /// The largest share a setting may give, in hundredths.
    pub const MOST_PCT: u32 = 50;
    /// The most a share comes to, in nanoseconds: every program's rings hold that beyond the
    /// longest wait that may be set ([`NetWait::MOST_MS`]).
    pub const MOST_NS: i64 = 100_000_000;

    /// With the usual least and a share of `pct` hundredths.
    pub fn of_pct(pct: u32) -> Self {
        Self {
            share_pct: pct.min(Self::MOST_PCT),
            ..Self::default()
        }
    }

    /// The fixed least alone: for a delay that is set by hand, and where sound is only handed
    /// on inside one program.
    pub fn alone(self) -> Self {
        Self {
            share_pct: 0,
            ..self
        }
    }

    /// `needs` with its room, whatever room was in it before: what a path needs, its network
    /// waited for as `wait` says. The share is of all of it but what the source added. No lock
    /// and no memory.
    pub fn on(self, needs: Delay, wait: NetWait) -> Delay {
        let least = self.least_ns.max(0);
        let own = needs.set(Part::Safety, 0).set(Part::Source, 0).total_ns();
        let pct = i128::from(self.share_pct.min(Self::MOST_PCT));
        // (No more than half of an `i64`: it fits.)
        let share = ((i128::from(own) * pct / 100) as i64).min(Self::MOST_NS);
        // (What the setting leaves beyond what is waited for the network anyway.)
        let free = wait
            .most_ns()
            .map_or(i64::MAX, |most| (most - needs.part(Part::Network)).max(0));
        let more = (share - least).max(0).min(free);
        needs.set(Part::Safety, least.saturating_add(more))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    /// A block of 5 ms and `network` ns on its way.
    fn path(network: i64) -> Delay {
        Delay::none()
            .with(Part::Source, 5 * MS)
            .with(Part::Network, network)
    }

    fn room(safety: Safety, network: i64, wait: NetWait) -> i64 {
        safety.on(path(network), wait).part(Part::Safety)
    }

    /// A long way gets a twentieth of what it takes, a short one the fixed least, and with no
    /// share every one does.
    #[test]
    fn a_long_path_gets_a_share_and_a_short_one_the_least() {
        let usual = Safety::default();
        for (network, want) in [
            (0, 300_000),
            // (Where the two are alike.)
            (6 * MS, 300_000),
            (7 * MS, 350_000),
            (40 * MS, 2 * MS),
            (200 * MS, 10 * MS),
        ] {
            assert_eq!(room(usual, network, NetWait::Auto), want, "{network}");
            assert_eq!(room(Safety::of_pct(0), network, NetWait::Auto), 300_000);
            assert_eq!(room(usual.alone(), network, NetWait::Auto), 300_000);
        }
        // No larger share than the largest, no more of it than the rings hold, and no figure
        // is too large.
        assert_eq!(Safety::of_pct(1_000).share_pct, Safety::MOST_PCT);
        let most = Safety::of_pct(50);
        assert_eq!(room(most, 1_000 * MS, NetWait::Auto), Safety::MOST_NS);
        assert_eq!(room(most, i64::MAX, NetWait::Auto), Safety::MOST_NS);
    }

    /// What the source added before is in no share: a chain of programs adds up no margins. What
    /// this end does itself is.
    #[test]
    fn what_was_added_before_this_connection_counts_for_nothing() {
        let usual = Safety::default();
        for added in [0, 5 * MS, 60 * MS, 500 * MS] {
            let needs = path(40 * MS).set(Part::Source, added);
            let all = usual.on(needs, NetWait::Auto);
            assert_eq!(all.part(Part::Safety), 2 * MS, "{added}");
            assert_eq!(all.total_ns(), added + 42 * MS, "{added}");
        }
        let held = path(40 * MS).with(Part::Processing, 10 * MS);
        assert_eq!(usual.on(held, NetWait::Auto).part(Part::Safety), 2_500_000);
    }

    /// Given to what it gave before, again and again, the room stays what it was; and it goes
    /// back with the need.
    #[test]
    fn the_room_does_not_grow_by_itself() {
        let usual = Safety::default();
        let mut needs = usual.on(path(40 * MS), NetWait::Auto);
        for _ in 0..1_000 {
            needs = usual.on(needs, NetWait::Auto);
        }
        assert_eq!(needs.total_ns(), 47 * MS);
        let less = usual.on(needs.set(Part::Network, 0), NetWait::Auto);
        assert_eq!(less.total_ns(), 5_300_000);
    }

    /// A fixed wait is that and the least; under a ceiling the share takes only what the
    /// ceiling leaves.
    #[test]
    fn a_wait_that_is_set_is_kept() {
        let usual = Safety::default();
        assert_eq!(
            room(usual, 35 * MS, NetWait::Fixed(35 * MS)),
            300_000,
            "fixed"
        );
        for (ceiling, want) in [
            (35 * MS, 300_000),
            (36 * MS, 1_300_000),
            (95 * MS, 1_750_000),
            // (More is waited than it says: a source's own room.)
            (10 * MS, 300_000),
        ] {
            let wait = NetWait::Ceiling(ceiling);
            assert_eq!(room(usual, 35 * MS, wait), want, "{ceiling}");
        }
    }
}
