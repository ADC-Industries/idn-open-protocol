//! One delay for what must be heard and seen together.
//!
//! A [`Group`] holds everything that belongs together: the sound and the pictures of a
//! source, of a program, of a wall of screens. Each member says what it needs
//! ([`Delay`]): sound its known parts and what its network taught; pictures their
//! encoding, wire, decoding, the wait for a refresh and the screen's own delay. The
//! group's delay is the largest need among its members, and every member is heard or
//! shown at `stamp + the group's delay`. Neither sound nor pictures wait for the other
//! in code of their own.
//!
//! A group is also the link: a member with a slow path raises the members of its own
//! group and nobody else. A source that is linked with nothing is a group of one.

use crate::delay::{Delay, Held, HoldSettings};
use crate::time::Ns;

/// What kind of thing a member is. For state only: the rule is the same for all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Sound.
    Sound,
    /// Pictures.
    Pictures,
}

/// A member's name inside its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MemberId(u32);

#[derive(Clone, Debug)]
struct Member {
    id: MemberId,
    name: String,
    kind: Kind,
    need: Delay,
}

/// One member as state shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberState {
    /// Its name inside the group.
    pub id: MemberId,
    /// What it was called when it joined.
    pub name: String,
    /// Sound or pictures.
    pub kind: Kind,
    /// What it needs, part by part.
    pub need: Delay,
    /// How long it waits for the others: the group's delay in force less its own need.
    pub waits_ns: i64,
    /// Whether its need is the largest: it sets the group's delay.
    pub leads: bool,
}

/// Things that are heard and seen at the same moment.
#[derive(Clone, Debug)]
pub struct Group {
    members: Vec<Member>,
    held: Held,
    next: u32,
}

impl Group {
    /// An empty group.
    pub fn new(settings: HoldSettings) -> Self {
        Self {
            members: Vec::new(),
            held: Held::new(settings),
            next: 0,
        }
    }

    /// Adds a member that needs nothing yet.
    pub fn join(&mut self, name: &str, kind: Kind) -> MemberId {
        let id = MemberId(self.next);
        self.next += 1;
        self.members.push(Member {
            id,
            name: name.to_owned(),
            kind,
            need: Delay::none(),
        });
        id
    }

    /// Takes a member out. The group's delay falls slowly if that member set it.
    pub fn leave(&mut self, id: MemberId) {
        self.members.retain(|m| m.id != id);
    }

    /// Says what a member needs now. False if it is not in the group.
    pub fn need(&mut self, id: MemberId, need: Delay) -> bool {
        match self.members.iter_mut().find(|m| m.id == id) {
            Some(m) => {
                m.need = need;
                true
            }
            None => false,
        }
    }

    /// The largest need among the members, and whose it is. The first of equals.
    pub fn wanted(&self) -> Option<(MemberId, Delay)> {
        let mut best: Option<&Member> = None;
        for m in &self.members {
            if best.is_none_or(|b| m.need.total_ns() > b.need.total_ns()) {
                best = Some(m);
            }
        }
        best.map(|m| (m.id, m.need))
    }

    /// The group's delay in force at `now`, in nanoseconds. Call it as time goes on: a
    /// larger need is taken at once, a smaller one is moved to slowly.
    pub fn follow(&mut self, now: Ns) -> i64 {
        let wanted = self.wanted().map_or(0, |w| w.1.total_ns());
        self.held.follow(wanted, now)
    }

    /// Lets go of what was needed before now: the delay in force may fall to what is
    /// needed from here on. For when a member's first moments are over, which are not like
    /// what comes (a card's first second).
    pub fn let_go(&mut self) {
        self.held.let_go();
    }

    /// Begins the delay in force anew: the next is what is needed then, taken as it is. For
    /// when what was needed before belongs to a source that is taken another way from here on
    /// ([`Held::begin_anew`]).
    pub fn begin_anew(&mut self) {
        self.held.begin_anew();
    }

    /// The group's delay in force as of the last [`Group::follow`].
    pub fn delay_ns(&self) -> i64 {
        self.held.ns()
    }

    /// When something stamped `stamp` is heard or shown: the stamp and the delay in
    /// force.
    pub fn due(&self, stamp: Ns) -> Ns {
        stamp + i128::from(self.held.ns())
    }

    /// How often the group's delay had to rise since the start.
    pub fn rises(&self) -> u64 {
        self.held.rises()
    }

    /// How many members there are.
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Whether nothing is in the group.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Every member, for state.
    pub fn state(&self) -> Vec<MemberState> {
        let leader = self.wanted().map(|w| w.0);
        self.members
            .iter()
            .map(|m| MemberState {
                id: m.id,
                name: m.name.clone(),
                kind: m.kind,
                need: m.need,
                waits_ns: (self.held.ns() - m.need.total_ns()).max(0),
                leads: Some(m.id) == leader,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delay::Part;

    const MS: i64 = 1_000_000;

    fn at(seconds: f64) -> Ns {
        (seconds * 1e9) as Ns
    }

    fn sound(network_ms: i64) -> Delay {
        Delay::none()
            .with(Part::Block, 2 * MS)
            .with(Part::Network, network_ms * MS)
    }

    // A test double for pictures: encoding, wire, decoding, a refresh and the screen.
    fn pictures(wire_ms: i64) -> Delay {
        Delay::none()
            .with(Part::Source, 8 * MS)
            .with(Part::Network, wire_ms * MS)
            .with(Part::Processing, 6 * MS)
            .with(Part::Output, 17 * MS)
    }

    #[test]
    fn the_latest_member_sets_the_delay_of_all() {
        let mut g = Group::new(HoldSettings::default());
        assert!(g.is_empty());
        assert_eq!(g.follow(at(0.0)), 0);
        let s = g.join("camera 1 sound", Kind::Sound);
        let p = g.join("camera 1 pictures", Kind::Pictures);
        assert!(g.need(s, sound(1)));
        assert!(g.need(p, pictures(2)));
        assert_eq!(g.wanted(), Some((p, pictures(2))));
        assert_eq!(g.follow(at(1.0)), 33 * MS);
        // Sound and pictures stamped alike are due at the same moment.
        assert_eq!(g.due(at(5.0)), at(5.0) + 33_000_000);
        let state = g.state();
        assert_eq!(state.len(), 2);
        assert_eq!((state[0].leads, state[0].waits_ns), (false, 30 * MS));
        assert_eq!((state[1].leads, state[1].waits_ns), (true, 0));
        assert_eq!(state[1].kind, Kind::Pictures);
    }

    #[test]
    fn a_slow_member_raises_only_its_own_group() {
        let mut wired = Group::new(HoldSettings::default());
        let mut wifi = Group::new(HoldSettings::default());
        let a = wired.join("microphone", Kind::Sound);
        let b = wifi.join("phone", Kind::Sound);
        wired.need(a, sound(0));
        wifi.need(b, sound(40));
        assert_eq!(wired.follow(at(1.0)), 2 * MS);
        assert_eq!(wifi.follow(at(1.0)), 42 * MS);
        // Linked by the operator: both in one group, and the microphone waits.
        let c = wifi.join("microphone", Kind::Sound);
        wifi.need(c, sound(0));
        assert_eq!(wifi.follow(at(2.0)), 42 * MS);
        assert_eq!(wifi.state()[1].waits_ns, 40 * MS);
    }

    #[test]
    fn a_rise_is_at_once_and_a_fall_is_slow() {
        let mut g = Group::new(HoldSettings {
            hold_ns: 0,
            ..HoldSettings::default()
        });
        let s = g.join("sound", Kind::Sound);
        let p = g.join("pictures", Kind::Pictures);
        g.need(s, sound(1));
        g.need(p, pictures(2));
        assert_eq!(g.follow(at(0.0)), 33 * MS);
        // The pictures' path gets slower.
        g.need(p, pictures(12));
        assert_eq!(g.follow(at(1.0)), 43 * MS);
        assert_eq!(g.rises(), 1);
        // The pictures leave: the sound's 3 ms are wanted, reached at 1 ms a second.
        g.leave(p);
        assert!(!g.need(p, pictures(2)));
        assert_eq!(g.len(), 1);
        assert_eq!(g.follow(at(2.0)), 42 * MS);
        assert_eq!(g.follow(at(11.0)), 33 * MS);
        assert_eq!(g.follow(at(100.0)), 3 * MS);
        assert_eq!(g.delay_ns(), 3 * MS);
    }

    #[test]
    fn what_was_needed_at_first_is_let_go_of() {
        let mut g = Group::new(HoldSettings::default());
        let s = g.join("sound", Kind::Sound);
        g.need(s, sound(40));
        assert_eq!(g.follow(at(0.0)), 42 * MS);
        g.need(s, sound(1));
        // Held for a while, as any need is, unless it is let go of.
        assert_eq!(g.follow(at(1.0)), 42 * MS);
        g.let_go();
        assert_eq!(g.follow(at(2.0)), 41 * MS);
    }
}
