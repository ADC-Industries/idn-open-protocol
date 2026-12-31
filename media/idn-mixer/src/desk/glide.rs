//! A level on its way: every gain of the desk's mix (faders, mutes, pans, sends, trims, bus
//! levels, dim) goes to a new value along a straight line, sample by sample.
//!
//! A way is told by where it began, where it ends, the sample it began at and its length.
//! Each sample's level is worked out from those alone, so it is the same however the desk's
//! samples are cut into blocks.

/// The way of one level to another.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Glide {
    from: f32,
    to: f32,
    /// The count of the desk's samples it began at.
    start: u64,
    /// Its samples (0: no way, the level stands).
    len: u32,
}

impl Glide {
    /// Whether it was on its way when last looked at.
    #[inline(always)]
    pub fn runs(&self) -> bool {
        self.len > 0
    }

    fn step(&self) -> f32 {
        (self.to - self.from) / self.len as f32
    }

    /// The level of the last of its first `done` samples (0: where it began).
    fn after(&self, done: u32) -> f32 {
        if done >= self.len {
            self.to
        } else {
            self.from + self.step() * done as f32
        }
    }

    /// How many of its samples lie before sample `at`.
    fn done(&self, at: u64) -> u32 {
        u32::try_from(at.saturating_sub(self.start)).unwrap_or(u32::MAX)
    }
}

/// How a level that is not at its target goes there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Go {
    /// A change begins here: the samples its levels take (0: none does).
    pub len: u32,
    /// The change moves this level: it goes over `len` also when it was on its way
    /// elsewhere. (One it doesn't move keeps the time its way has left.)
    pub moved: bool,
    /// What follows no change (the automix, a ducker, audio follows video: worked out once a
    /// block) goes over a block.
    pub block: u32,
}

/// One level over a run of samples: a line for the first `n`, then flat.
#[derive(Debug, Clone, Copy)]
pub(super) struct Run {
    base: f32,
    step: f32,
    done: u32,
    n: usize,
    to: f32,
}

impl Run {
    #[inline(always)]
    pub fn flat(to: f32) -> Run {
        Run {
            base: to,
            step: 0.0,
            done: 0,
            n: 0,
            to,
        }
    }

    /// The gain of sample `k` of the run.
    #[inline(always)]
    pub fn at(&self, k: usize) -> f32 {
        if k < self.n { self.on_line(k) } else { self.to }
    }

    #[inline(always)]
    fn on_line(&self, k: usize) -> f32 {
        self.base + self.step * (self.done as usize + k + 1) as f32
    }

    /// Whether it is this level throughout.
    #[inline(always)]
    pub fn stands_at(&self, level: f32) -> bool {
        self.n == 0 && self.to == level
    }

    /// `x` at this level added to `to`.
    // (Two loops with no choice in them, so that both run several samples at a time.)
    #[inline(always)]
    pub fn add(&self, to: &mut [f32], x: &[f32]) {
        let n = self.n.min(to.len()).min(x.len());
        let ((line, flat), (x_line, x_flat)) = (to.split_at_mut(n), x.split_at(n));
        for (k, (o, &v)) in line.iter_mut().zip(x_line).enumerate() {
            *o += v * self.on_line(k);
        }
        for (o, &v) in flat.iter_mut().zip(x_flat) {
            *o += v * self.to;
        }
    }

    /// `x` at this level into `to`.
    #[inline(always)]
    pub fn put(&self, to: &mut [f32], x: &[f32]) {
        let n = self.n.min(to.len()).min(x.len());
        let ((line, flat), (x_line, x_flat)) = (to.split_at_mut(n), x.split_at(n));
        for (k, (o, &v)) in line.iter_mut().zip(x_line).enumerate() {
            *o = v * self.on_line(k);
        }
        for (o, &v) in flat.iter_mut().zip(x_flat) {
            *o = v * self.to;
        }
    }

    /// `x` turned to this level in place.
    #[inline(always)]
    pub fn scale(&self, x: &mut [f32]) {
        let (line, flat) = x.split_at_mut(self.n.min(x.len()));
        for (k, v) in line.iter_mut().enumerate() {
            *v *= self.on_line(k);
        }
        for v in flat {
            *v *= self.to;
        }
    }
}

/// The level `now`, with its way `way`, over the `n` samples from sample `at` on, wanted at
/// `want` from there: how it runs. Both are left as they are after those samples.
#[inline(always)]
pub(super) fn follow(now: &mut f32, way: &mut Glide, want: f32, go: Go, at: u64, n: usize) -> Run {
    let mut done = 0;
    if way.runs() {
        // (By the count, not by what was run: a strip at rest runs nothing, and its levels
        // get there all the same.)
        done = way.done(at);
        *now = way.after(done);
        if done >= way.len {
            *way = Glide::default();
        }
    }
    let target = if way.runs() { way.to } else { *now };
    if want != target {
        let len = if go.len > 0 && (go.moved || !way.runs()) {
            go.len
        } else if way.runs() {
            way.len - done
        } else if n == go.block as usize {
            // The usual block with no change in it: straight across it.
            let run = Run {
                base: *now,
                step: (want - *now) / n as f32,
                done: 0,
                n,
                to: want,
            };
            *now = want;
            return run;
        } else {
            go.block
        };
        *way = Glide {
            from: *now,
            to: want,
            start: at,
            len: len.max(1),
        };
        done = 0;
    }
    if !way.runs() {
        return Run::flat(*now);
    }
    let run = Run {
        base: way.from,
        step: way.step(),
        done,
        n: ((way.len - done - 1) as usize).min(n),
        to: way.to,
    };
    let end = done.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
    *now = way.after(end);
    if end >= way.len {
        *way = Glide::default();
    }
    run
}

/// One level with its way.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Level {
    /// As it plays now (`None`: not played yet, it begins at what is first wanted).
    now: Option<f32>,
    way: Glide,
}

impl Level {
    pub fn at(now: f32) -> Level {
        Level {
            now: Some(now),
            way: Glide::default(),
        }
    }

    /// Silent, and not on its way to anything else.
    #[inline(always)]
    pub fn silent(&self) -> bool {
        self.now == Some(0.0) && !self.way.runs()
    }

    /// See [`follow`].
    #[inline(always)]
    pub fn follow(&mut self, want: f32, go: Go, at: u64, n: usize) -> Run {
        let now = self.now.get_or_insert(want);
        follow(now, &mut self.way, want, go, at, n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANGE: Go = Go {
        len: 96,
        moved: true,
        block: 128,
    };
    const NONE: Go = Go { len: 0, ..CHANGE };

    /// The gains of `total` samples from `from` to `to`, the change at the first of them, run
    /// in pieces of `piece`.
    fn gains(from: f32, to: f32, piece: usize, total: usize) -> Vec<f32> {
        let mut l = Level::at(from);
        let mut out = Vec::new();
        while out.len() < total {
            let go = if out.is_empty() { CHANGE } else { NONE };
            let run = l.follow(to, go, 1000 + out.len() as u64, piece);
            out.extend((0..piece).map(|k| run.at(k)));
        }
        out.truncate(total);
        out
    }

    /// The same way in pieces of any size, to the last bit; it moves from its first sample,
    /// ends after its length and takes no step larger than its share.
    #[test]
    fn a_way_is_the_same_in_pieces_of_any_size() {
        let whole = gains(1.0, 0.1, 480, 480);
        for piece in [1, 7, 32, 64, 96, 128] {
            assert_eq!(gains(1.0, 0.1, piece, 480), whole, "{piece}");
        }
        assert!(whole[0] < 1.0);
        assert!(whole[94] > 0.1 && whole[95..].iter().all(|&g| g == 0.1));
        let steps = whole.windows(2).map(|w| (w[1] - w[0]).abs());
        assert!(steps.fold(1.0 - whole[0], f32::max) < 0.9 / 96.0 * 1.01);
    }

    /// A new target midway: by a change that moves the level, over the change's length; by
    /// anything else, over what is left. From where it is, both times.
    #[test]
    fn a_new_target_midway() {
        let ends = |go: Go| {
            let mut l = Level::at(0.0);
            l.follow(1.0, CHANGE, 0, 48);
            let run = l.follow(0.0, go, 48, 200);
            assert!((run.at(0) - 0.5).abs() < 0.02, "{}", run.at(0));
            (0..200).position(|k| run.at(k) == 0.0).expect("arrived") + 1
        };
        assert_eq!(ends(CHANGE), 96);
        assert_eq!(ends(NONE), 48);
        let other = Go {
            moved: false,
            ..CHANGE
        };
        assert_eq!(ends(other), 48);
    }

    /// Samples a level's strip did not run count: it is where it would have been.
    #[test]
    fn a_way_goes_on_while_nothing_is_run() {
        let mut l = Level::at(0.0);
        l.follow(1.0, CHANGE, 0, 32);
        assert!(l.follow(1.0, NONE, 5000, 32).stands_at(1.0));
    }
}
