//! Sound a recording's writer couldn't take yet, its queue being full: it goes with the next
//! stretch, numbered and stamped from its own start, up to 2 s; beyond that the oldest is
//! dropped, counted and said. (It was dropped without a word, or went stamped as what it was
//! written with: the recording had a hole as long as it had waited, then lost as much sound.)

use super::*;
use idn_sound::time::Account;

/// The most kept for a writer, seconds.
const KEPT_S: usize = 2;

/// What one writer is owed.
pub(super) struct Owed {
    /// Whose writer, for the log.
    who: &'static str,
    sound: Option<Numbered>,
    /// Samples of each channel dropped so far, and the log's throttle for saying so.
    dropped: u64,
    said: idn_open_protocol::log::Throttle,
}

/// Sound with the stamps of its start (timecode, timestamp), and its place on the sample
/// timeline.
pub(super) type Numbered = (Vec<Vec<f32>>, (i64, i64), Account);

/// What lies between `n` samples held from the number `held` says and those from `next`, in
/// samples (below zero: that many are in both). `None`: they are not of one count.
fn between(held: &Account, n: usize, next: &Account) -> Option<i64> {
    (held.clock == next.clock && held.rate == next.rate)
        .then(|| next.first - (held.first + n as i64))
}

impl Owed {
    pub(super) fn new(who: &'static str) -> Owed {
        Owed {
            who,
            sound: None,
            dropped: 0,
            said: idn_open_protocol::log::Throttle::new(Duration::from_secs(10)),
        }
    }

    /// `sound`, taken at `at` (timecode, timestamp), its first sample the one `account` says,
    /// after what is owed: all there is to write now, with the stamps and the number of its own
    /// first sample. Numbers missing between what is owed and what comes are silence, numbers in
    /// both are left out of what comes.
    pub(super) fn with(
        &mut self,
        sound: Vec<Vec<f32>>,
        at: (i64, i64),
        account: Account,
    ) -> Numbered {
        let rate = account.rate;
        let most = rate as usize * KEPT_S;
        let (mut all, at, account) = match self.sound.take() {
            Some((mut held, from, was)) => {
                let n = held.first().map_or(0, Vec::len);
                let hole = between(&was, n, &account);
                match hole.filter(|h| h.unsigned_abs() <= most as u64) {
                    Some(hole) => {
                        let (quiet, twice) = (hole.max(0) as usize, (-hole).max(0) as usize);
                        if held.len() < sound.len() {
                            held.resize(sound.len(), vec![0.0; n]);
                        }
                        for (h, s) in held.iter_mut().zip(&sound) {
                            h.resize(n + quiet, 0.0);
                            h.extend_from_slice(&s[twice.min(s.len())..]);
                        }
                        (held, from, was)
                    }
                    // (Of another count: what waited can't go with it.)
                    None => {
                        self.dropped += n as u64;
                        (sound, at, account)
                    }
                }
            }
            None => (sound, at, account),
        };
        let over = all.first().map_or(0, |c| c.len().saturating_sub(most));
        if over == 0 {
            return (all, at, account);
        }
        for c in &mut all {
            c.drain(..over.min(c.len()));
        }
        self.dropped += over as u64;
        self.said.log(
            &format!(
                "switcher: {}'s writer is over {KEPT_S} s behind: {over} samples of each channel dropped ({} so far)",
                self.who, self.dropped
            ),
            "drops",
        );
        let d = over as i64 * 10_000_000 / i64::from(rate.max(1));
        (all, (at.0 + d, at.1 + d), account.skip(over))
    }

    /// The writer couldn't take this.
    pub(super) fn keep(&mut self, (sound, at, account): Numbered) {
        if sound.first().is_some_and(|c| !c.is_empty()) {
            self.sound = Some((sound, at, account));
        }
    }

    /// Samples of each channel dropped so far.
    #[cfg(test)]
    pub(super) fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound::time::Clock;

    const RATE: u32 = 48_000;

    fn account(first: i64) -> Account {
        Account::taken(first, RATE, Clock::Site(7))
    }

    /// `n` samples, each its own number.
    fn block(first: i64, n: i64) -> Vec<Vec<f32>> {
        vec![(first..first + n).map(|v| v as f32).collect(); 2]
    }

    /// A writer that is behind gets what waited with what comes, under the number of the first
    /// sample that waited; past 2 s the oldest goes and the number with it.
    #[test]
    fn what_waits_keeps_its_number() {
        let mut o = Owed::new("a test");
        let all = o.with(block(480, 480), (100_000, 7), account(480));
        o.keep(all);
        let all = o.with(block(960, 480), (200_000, 7), account(960));
        assert_eq!(all, (block(480, 960), (100_000, 7), account(480)));
        o.keep(all);
        let (all, at, a) = o.with(block(1_440, 96_000), (0, 0), account(1_440));
        assert_eq!((all, a), (block(1_440, 96_000), account(1_440)));
        assert_eq!((at.0, o.dropped()), (300_000, 960));
    }

    /// Numbers missing between the two are silence, those in both go once; sound of another
    /// clock's count goes on its own.
    #[test]
    fn each_sample_goes_at_its_number() {
        let mut o = Owed::new("a test");
        o.keep((block(0, 100), (0, 0), account(0)));
        let (all, at, a) = o.with(block(150, 50), (0, 0), account(150));
        assert_eq!((all[0].len(), a), (200, account(0)));
        assert_eq!((all[0][99], all[0][100], all[0][149]), (99.0, 0.0, 0.0));
        assert_eq!((all[0][150], all[0][199]), (150.0, 199.0));
        o.keep((all, at, a));
        let (all, at, a) = o.with(block(180, 40), (0, 0), account(180));
        assert_eq!((all[1].len(), all[1][219], a), (220, 219.0, account(0)));
        o.keep((all, at, a));
        let other = Account::taken(9, RATE, Clock::Site(8));
        let (all, _, a) = o.with(block(9, 40), (0, 0), other);
        assert_eq!((all, a, o.dropped()), (block(9, 40), other, 220));
    }
}
