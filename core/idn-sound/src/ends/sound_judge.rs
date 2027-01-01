//! The judgement of a source's clock alone, for a receiver that places the sound itself.

use super::{Grade, Steps, Told, Trust, TrustSettings};
use crate::missed::Missed;
use crate::slide::Numbers;
use crate::time::{Account, Ns, length_ns};
use crate::way::{Limit, Trips};

/// Whether a source's numbers are believed, by the rules [`NetIn`](super::NetIn) goes by
/// ([`TrustSettings`]): for a receiver that can't use it, since it decodes a source's sound
/// channel by channel into places of its own, and only needs to know whose time to place it
/// by.
///
/// It also knows how long at most that receiver waits. Sound that comes later than that by
/// the numbers is not heard, whatever is wrong (the clock, or a way that takes too long for
/// that wait). So the numbers are gone by from the first block on if that is in time, else
/// once hardly any was not for [`TrustSettings::late_for_ns`], and no longer when more than
/// [`TrustSettings::lost_most_percent`] of that time are lost by them.
///
/// It takes no memory after it is made.
#[derive(Clone, Debug)]
pub struct SoundJudge {
    settings: TrustSettings,
    /// How late sound may come and still be heard. `None`: as late as it likes.
    waited_ns: Option<i64>,
    trust: Trust,
    steps: Steps,
    trips: Trips,
    limit: Limit,
    /// Whether the sound comes in time by the numbers as they are now.
    right: bool,
    /// Whether there was a block at all.
    heard: bool,
    /// The numbers have lain where they do since then, and `true` until the first block there
    /// is noted: how late the sound came before that says nothing of [`SoundJudge::way_ns`].
    lies_since: Option<Ns>,
    moved: bool,
}

/// What [`SoundJudge::note`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Judged {
    /// The sound is placed by the source's numbers from this block on; else by when it
    /// arrives.
    pub by_numbers: bool,
    /// The source's clock was found to have been set ([`Steps`]), once for each time: how
    /// late its sound came before says nothing of how late it comes now.
    pub set: bool,
}

impl SoundJudge {
    /// `waited_ns`: how late sound may come by the source's numbers and still be heard, in
    /// nanoseconds; `None`: it is waited for as long as it takes.
    pub fn new(settings: TrustSettings, waited_ns: Option<i64>) -> Self {
        Self {
            settings,
            waited_ns: waited_ns.map(|ns| ns.max(1)),
            trust: Trust::default(),
            steps: Steps::default(),
            trips: Trips::default(),
            limit: Limit::default(),
            right: false,
            heard: false,
            lies_since: None,
            moved: false,
        }
    }

    /// The round trip of the connection the sound comes over, measured at `now`
    /// ([`NetIn::round_trip`](super::NetIn::round_trip)).
    pub fn round_trip(&mut self, trip_ns: Option<i64>, now: Ns) {
        self.trips.note(trip_ns, now);
    }

    /// Another source, or one whose numbers aren't on this machine's clock: nothing seen
    /// before counts. (The connection is the same: its round trips are kept.)
    pub fn begin_again(&mut self) {
        if self.heard {
            self.trust = Trust::default();
            self.steps = Steps::default();
            (self.right, self.heard) = (false, false);
            (self.lies_since, self.moved) = (None, false);
        }
    }

    /// Notes a block of `len` samples with the source's own numbers, `off_ns` old as it
    /// arrives at `now` (less than 0: ahead). `here_ns`: for how much of that it lay here while
    /// this program stood still ([`Still::within`](crate::still::Still::within); 0: not known).
    /// What was not heard for that alone speaks against no numbers.
    pub fn note(
        &mut self,
        account: &Account,
        len: i64,
        off_ns: i64,
        here_ns: i64,
        now: Ns,
    ) -> Judged {
        if std::mem::take(&mut self.moved) {
            self.lies_since = Some(now);
        }
        let length = length_ns(len, account.rate);
        self.limit = self.trips.limit(&self.settings, length);
        let was = self.by_numbers();
        let set = self.steps.note(account, len, off_ns, now, &self.settings);
        if set {
            self.trust.set_anew();
            self.right = false;
        }
        let told = Told {
            off_ns,
            here_ns,
            length_ns: length,
            now,
            most_ns: i64::MAX,
            limit: self.limit,
            waited_ns: self.waited_ns,
            used: self.right,
            block: Some(Numbers {
                first: account.first,
                len,
                by: 0,
            }),
        };
        let (_, changed) = self.trust.judge(&self.settings, told);
        if changed {
            // (A step that led here is dealt with by that too.)
            self.steps = Steps::default();
            self.right = !self.trust.doubted;
        } else if !self.right {
            let begins = self.trust.may_begin(&self.settings, self.waited_ns);
            self.right = begins && self.in_time(off_ns);
        }
        self.heard = true;
        if self.by_numbers() && !was && !changed {
            // In time from here on: how the blocks before lay says nothing of the numbers
            // that are gone by now, and a step between is dealt with.
            self.steps = Steps::default();
            self.trust.set_anew();
        }
        Judged {
            by_numbers: self.by_numbers(),
            set,
        }
    }

    /// The receiver saw the source's clock set back by `by_ns` before the block that is
    /// noted next, and goes on with its sound where it was: all of it is that much older by
    /// its numbers from here on. The step is not found again.
    pub fn set_back(&mut self, by_ns: i64) {
        self.steps = Steps::default();
        for least in self.trust.least.iter_mut().flatten() {
            *least = least.saturating_add(by_ns);
        }
        self.look_again();
    }

    /// The receiver has placed the sound anew by the source's numbers, since they lie
    /// elsewhere than they did. Whether it may go on by them. A step that was seen up to
    /// here is not found again.
    pub fn placed_anew(&mut self) -> bool {
        self.steps = Steps::default();
        self.look_again();
        self.by_numbers()
    }

    /// Whether the numbers still are ones by which sound comes in time. (What was lost by
    /// them where they lay before counts no more.)
    fn look_again(&mut self) {
        self.moved = true;
        self.trust.missed = Missed::default();
        self.right &= self.least_ns().is_none_or(|least| self.in_time(least));
    }

    fn by_numbers(&self) -> bool {
        self.right && !self.trust.doubted
    }

    /// Whether a block that is `off_ns` old may be of a clock that is right, and comes in
    /// time by it.
    fn in_time(&self, off_ns: i64) -> bool {
        // (The fixed limit that stands in for a round trip is no reason yet: a way may take
        // longer.)
        let way = self.trips.most().map(|_| self.limit.most_ns);
        let most = way.into_iter().chain(self.waited_ns).min().unwrap_or(0);
        self.settings.may_be_right(off_ns, most)
    }

    /// How far the numbers are trusted, as of the last block. `None`: there was none.
    pub fn grade(&self) -> Option<Grade> {
        self.heard.then(|| match self.clock_off_ns() {
            Some(off_ns) => Grade::NotBelieved { off_ns },
            None if self.right => Grade::Measured,
            None => Grade::Estimated,
        })
    }

    /// How old the numbers are as their sound arrives, in nanoseconds, while they are not
    /// believed (less than 0: ahead). `None`: they are, or that is not known yet.
    pub fn clock_off_ns(&self) -> Option<i64> {
        self.trust.doubted.then_some(self.trust.off_ns)
    }

    /// The least by which the blocks of the last 1 to 2 seconds were late by their numbers
    /// ([`NetIn::late_least_ns`](super::NetIn::late_least_ns)).
    pub fn least_ns(&self) -> Option<i64> {
        self.trust.least_ns()
    }

    /// What the way here takes at least, as far as the numbers tell: the least by which any
    /// block of the last half a minute or so was late by them (some 60 stretches of a sixth of
    /// [`TrustSettings::slide_for_ns`]), since they lie where they do. More than
    /// [`SoundJudge::least_ns`] it does not depend on whether the network is slow just now.
    pub fn way_ns(&self) -> Option<i64> {
        let least = self.least_ns()?;
        let here = |at: Ns| self.lies_since.is_none_or(|since| at >= since);
        let points = self.trust.slide.stretches().iter();
        let before = points.filter(|p| here(p.at)).map(|p| p.off_ns).min();
        Some(before.map_or(least, |before| before.min(least)))
    }

    /// While the numbers are not believed, and that may as well be for a way here that takes
    /// longer than was allowed for, or too long for what is waited, as for a wrong clock: that
    /// lateness, in nanoseconds ([`NetIn::way_or_clock_ns`](super::NetIn::way_or_clock_ns)).
    /// `None`: it is the clock, or it is believed.
    pub fn way_or_clock_ns(&self) -> Option<i64> {
        let trip = self.trips.most().is_some();
        self.trust
            .way_or_clock_ns(&self.settings, self.limit, trip, self.waited_ns)
    }
}
