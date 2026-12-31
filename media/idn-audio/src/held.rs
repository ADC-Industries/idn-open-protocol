//! How long sound was held before it is handed on, where its account doesn't say so yet.
//!
//! Whoever receives sound tells a wrong clock by its age: sound can't be older as it
//! arrives than its way here takes and than what was added to it before
//! (`idn_sound::ends::TrustSettings`). So what a card's driver or a stream's buffer holds has
//! to be in the account, or a right clock is taken for a wrong one. It is read off the sound
//! as it goes: the least it was older than its account says over the last seconds. (Single
//! blocks are older: the thread's lateness, which is no part of it.)

use idn_sound::time::{Account, Clock, Ns};

/// The stretch the least is taken of, in nanoseconds (it is kept for one to two of them).
const STRETCH_NS: Ns = 1_000_000_000;

/// What the blocks of one path are held for.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Held {
    clock: Option<Clock>,
    since: Ns,
    /// The least of this stretch and of the one before, in nanoseconds.
    least: [Option<i64>; 2],
}

impl Held {
    /// `account` as its block is handed on at `now`, read from `clock`: with what it was held
    /// for added, `most_ns` at the most. (Older than that: its clock may be wrong, and that
    /// is to be seen.)
    ///
    /// By numbers of another clock it can't be seen, but whatever holds the sound goes on doing
    /// so when a clock gets another name: as much as was found last is added.
    pub(crate) fn on(&mut self, account: Account, now: Ns, clock: Clock, most_ns: i64) -> Account {
        if !account.clock.same_as(&clock) {
            let least = self.least.iter().flatten().min().copied();
            return account.after(least.map_or(0, |ns| u32::try_from(ns).unwrap_or(u32::MAX)));
        }
        if self.clock != Some(clock) || !(0..STRETCH_NS).contains(&(now - self.since)) {
            let same = self.clock == Some(clock) && now >= self.since;
            self.least = [None, self.least[0].filter(|_| same)];
            (self.clock, self.since) = (Some(clock), now);
        }
        let held = (now - account.earliest()).clamp(0, Ns::from(most_ns.max(0))) as i64;
        let least = self.least[0].map_or(held, |least| least.min(held));
        self.least[0] = Some(least);
        let least = self.least[1].map_or(least, |before| before.min(least));
        account.after(u32::try_from(least).unwrap_or(u32::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound::time::start_of;

    const RATE: u32 = 48_000;
    const MS: i64 = 1_000_000;

    /// What is added to blocks of 5 ms handed on `late(i)` ms after they were whole.
    fn added(clock: Clock, late: impl Fn(i64) -> i64) -> Vec<i64> {
        let mut held = Held::default();
        (0..1_000)
            .map(|i| {
                let account = Account::taken(i * 240, RATE, Clock::Site(7)).after(5_000_000);
                let now = start_of((i + 1) * 240, RATE) + Ns::from(late(i) * MS);
                let on = held.on(account, now, clock, 30 * MS);
                i64::from(on.added_ns - account.added_ns) / MS
            })
            .collect()
    }

    /// The least counts and not a block that comes late; what is off by more than sound is
    /// held for stays to be seen; and nothing is added to numbers of another clock.
    #[test]
    fn what_is_always_there_is_added() {
        let some_late = |i: i64| if i % 3 == 0 { 20 } else { 12 };
        assert!(
            added(Clock::Site(7), some_late)[1..]
                .iter()
                .all(|a| *a == 12)
        );
        assert!(added(Clock::Site(7), |_| 300).iter().all(|a| *a == 30));
        assert!(added(Clock::Site(7), |_| -40).iter().all(|a| *a == 0));
        assert!(added(Clock::Own(7), some_late).iter().all(|a| *a == 0));
        // Held for longer from one block on: known after two seconds.
        let then = added(Clock::Site(7), |i| if i < 500 { 12 } else { 25 });
        assert_eq!((then[500], then[999]), (12, 25));
    }

    /// The site has another leader, and for 13 s the sound's numbers and this machine have
    /// different names for the time: as much is added all along.
    #[test]
    fn what_is_held_is_added_while_the_names_differ() {
        let mut held = Held::default();
        for i in 0..6_000 {
            let differ = (1_000..3_600).contains(&i);
            let clock = Clock::Site(if differ { 8 } else { 7 });
            let account = Account::taken(i * 240, RATE, Clock::Site(7)).after(5_000_000);
            let late = if i % 3 == 0 { 20 } else { 12 };
            let now = start_of((i + 1) * 240, RATE) + Ns::from(late * MS);
            let on = held.on(account, now, clock, 30 * MS);
            let added = i64::from(on.added_ns - account.added_ns) / MS;
            assert!(i == 0 || added == 12, "block {i}: {added} ms");
        }
    }
}
