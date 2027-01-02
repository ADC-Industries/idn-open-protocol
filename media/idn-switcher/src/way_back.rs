//! How long all must have gone well before something that was put off for trouble is taken back:
//! a while, twice as long after each time the trouble came again soon after, and the first while
//! again once it has stayed away. Counted in turns (frames, pictures), not in time.

/// The turns asked for. Told of each turn that went well while it is taken back, of the way
/// back and of trouble.
#[derive(Debug, Default)]
pub(crate) struct WayBack {
    /// The turns asked for at first, and at most.
    first: u32,
    most: u32,
    /// How many times that has been doubled.
    doubled: u32,
    /// The turns since the way back, while no trouble came.
    since: Option<u32>,
    /// How many of those it takes until the trouble counts as over ([`settles`](Self::settles)).
    soon: Option<u32>,
}

impl WayBack {
    /// `first` turns in a row at first (none: always none), `most` at most.
    pub(crate) fn limits(&mut self, first: u32, most: u32) {
        (self.first, self.most) = (first, most.max(first));
    }

    /// For one whose trouble shows within `turns` turns of a way back: one that held for that
    /// long was right, and the next asks for the first ones again. (Unless set, trouble is soon
    /// after a way back for as long as the most turns ever asked for.)
    #[cfg(feature = "gpu")]
    pub(crate) fn settles(&mut self, turns: u32) {
        self.soon = Some(turns);
    }

    /// The turns in a row that must go well now.
    pub(crate) fn asked(&self) -> u32 {
        let times = 1u32.checked_shl(self.doubled).unwrap_or(u32::MAX);
        self.first.saturating_mul(times).min(self.most)
    }

    /// More turns than at first: the trouble came again soon after a way back.
    pub(crate) fn asks_more(&self) -> bool {
        self.doubled > 0
    }

    /// The way back is taken.
    pub(crate) fn back(&mut self) {
        self.since = Some(0);
    }

    /// A turn without trouble.
    pub(crate) fn goes_well(&mut self) {
        if let Some(n) = &mut self.since {
            *n = n.saturating_add(1);
            if self.soon.is_some_and(|soon| *n >= soon) {
                self.doubled = 0;
            }
        }
    }

    /// Trouble: the first since the way back counts. Soon after it (sooner than the most that is
    /// ever asked for, or as [`settles`](Self::settles) says) the turns asked for double; later
    /// they are the first ones again.
    pub(crate) fn trouble(&mut self) {
        match self.since.take() {
            Some(n) if n >= self.soon.unwrap_or(self.most) => self.doubled = 0,
            Some(_) if self.asked() < self.most => self.doubled += 1,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The turns asked for double with each trouble soon after a way back, up to the most; a
    /// second one before the next way back changes nothing; after a long good time they are the
    /// first again.
    #[test]
    fn the_turns_asked_for_double_and_come_down_again() {
        let mut w = WayBack::default();
        w.limits(60, 1000);
        w.trouble();
        assert_eq!(
            (w.asked(), w.asks_more()),
            (60, false),
            "no way back before it"
        );
        for asked in [120, 240, 480, 960, 1000, 1000] {
            w.back();
            (0..999).for_each(|_| w.goes_well());
            w.trouble();
            w.trouble();
            assert_eq!(w.asked(), asked);
        }
        w.back();
        (0..1000).for_each(|_| w.goes_well());
        w.trouble();
        assert_eq!((w.asked(), w.asks_more()), (60, false));
        // Where the trouble shows within 50 turns: a way back that held for those counts.
        #[cfg(feature = "gpu")]
        {
            let mut w = WayBack::default();
            w.limits(60, 1000);
            w.settles(50);
            for _ in 0..3 {
                w.back();
                (0..49).for_each(|_| w.goes_well());
                w.trouble();
            }
            assert_eq!(w.asked(), 480);
            w.back();
            (0..49).for_each(|_| w.goes_well());
            assert_eq!(w.asked(), 480);
            w.goes_well();
            assert_eq!(w.asked(), 60);
        }
        // None asked for at first: never any.
        w.limits(0, 1000);
        for _ in 0..40 {
            w.back();
            w.trouble();
            assert_eq!(w.asked(), 0);
        }
    }
}
