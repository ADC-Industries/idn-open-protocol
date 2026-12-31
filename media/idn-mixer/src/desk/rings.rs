//! Delay lines' rings made off the desk's thread: when a plugin's latency grows, up to a few
//! hundred of them are made longer; a longer delay set on a channel or an output takes one.
//! The desk says what it needs ([`Desk::rings_wanted`], [`Desk::needed_into`]), they are made
//! ([`Rings::make`]), and the change takes them in, leaving the old ones here.

use super::*;

/// Rings for the desk's line-up delays, and those they replaced. Dropped by the caller with
/// the desk let go. (The default: none, each made as it is needed.)
#[derive(Default)]
pub struct Rings {
    /// The lengths wanted, samples.
    wanted: Vec<usize>,
    /// Made, silent, not taken yet.
    ready: Vec<Vec<f32>>,
    /// Replaced.
    old: Vec<Vec<f32>>,
    /// The chains there will be, those with no buffer to the plugins yet, and that one's
    /// samples.
    chains: usize,
    unsent: usize,
    sample_room: usize,
    /// Made for them: the buffers, and the two lists they are kept in where those have too
    /// little room (the lists there were, afterwards).
    sends: Vec<ChainAudio>,
    outgoing: Vec<ChainAudio>,
    expect: Vec<u32>,
    /// The chains' list there was, and one that wasn't taken.
    pub(super) maps: [BTreeMap<u32, u32>; 2],
}

/// Room for the wants of the bus stages and the delays beside them (about 300).
const WANTS: usize = 512;

impl Rings {
    /// None yet, with room to note what a desk of `channels` channels wants for its chains.
    pub fn new(channels: usize) -> Rings {
        // (Two lines a channel.)
        Rings::with_room(WANTS + 2 * channels)
    }

    /// None yet, with room to note `wants` lengths.
    pub(super) fn with_room(wants: usize) -> Rings {
        Rings {
            wanted: Vec::with_capacity(wants),
            ..Rings::default()
        }
    }

    /// Nothing wanted.
    pub(super) fn clear(&mut self) {
        self.wanted.clear();
    }

    /// The rings wanted, made now: call it with the desk let go.
    pub fn make(&mut self) {
        self.ready = self
            .wanted
            .iter()
            .map(|&n| {
                let mut ring = vec![0.0f32; n];
                // (Each page written once here: a page the system only promised is given
                // at its first write, which was the clock thread's.)
                for x in ring.iter_mut().step_by(1024) {
                    *x = std::hint::black_box(0.0);
                }
                ring
            })
            .collect();
        self.old = Vec::with_capacity(self.wanted.len());
        self.wanted.clear();
        let send = |_| no_audio(self.sample_room);
        self.sends = (0..self.unsent).map(send).collect();
        self.outgoing = Vec::with_capacity(self.chains);
        self.expect = Vec::with_capacity(self.chains);
    }

    /// Room for `chains` chains in the lists of their blocks to the plugins and of those
    /// expected back, a buffer of `samples` for each: from what was made ready, else made
    /// here.
    pub(super) fn chain_room(
        &mut self,
        (outgoing, expect): (&mut Vec<ChainAudio>, &mut Vec<u32>),
        chains: usize,
        samples: usize,
    ) {
        if outgoing.capacity() < chains && self.outgoing.capacity() >= chains {
            self.outgoing.append(outgoing);
            std::mem::swap(outgoing, &mut self.outgoing);
        }
        while outgoing.len() < chains {
            let made = self.sends.pop();
            outgoing.push(made.unwrap_or_else(|| no_audio(samples)));
        }
        if expect.capacity() < chains && self.expect.capacity() >= chains {
            self.expect.append(expect);
            std::mem::swap(expect, &mut self.expect);
        }
        expect.reserve(chains.saturating_sub(expect.len()));
    }

    /// A ring for `d` to delay by up to `most` samples, if it has none long enough.
    pub(super) fn want(&mut self, d: &Delay, most: usize) {
        self.wanted.extend(d.short_for(most));
    }

    /// A silent ring of `n` samples: one made ready, else (the desk changed since it was
    /// asked) one made here.
    pub(super) fn take(&mut self, n: usize) -> Vec<f32> {
        match self.ready.iter().position(|r| r.len() == n) {
            Some(i) => self.ready.swap_remove(i),
            None => vec![0.0; n],
        }
    }

    /// A ring replaced, kept to be freed with the desk let go (freed here when it wasn't
    /// asked for: no room for it).
    pub(super) fn give(&mut self, old: Vec<f32>) {
        if self.old.len() < self.old.capacity() {
            self.old.push(old);
        }
    }
}

/// A chain's block to the plugins, none yet, with room for `samples`.
fn no_audio(samples: usize) -> ChainAudio {
    ChainAudio {
        chain: 0,
        channels: 0,
        frames: 0,
        data: Vec::with_capacity(samples),
    }
}

impl Desk {
    /// What [`Desk::set_plugins_in`] or [`Desk::set_chains_in`] with `chains` will need
    /// of `rings`, noted there: the desk is held for the look only.
    pub fn rings_wanted(&self, chains: &BTreeMap<u32, u32>, rings: &mut Rings) {
        rings.clear();
        rings.chains = chains.len();
        rings.unsent = chains.len().saturating_sub(self.inserts.outgoing.len());
        rings.sample_room = 2 * self.block;
        // (At most a second, as the desk takes them: `bounded_latency`.)
        let most = |l: Option<u32>| l.map(|l| l.min(self.hz) as usize);
        let x = &self.lineup;
        if let Some(n) = most(chains.range(0..MAIN_CHAIN).map(|(_, &l)| l).max()) {
            for d in x.delay.iter().chain(&x.dry) {
                rings.want(d, n);
            }
        }
        let (groups, mains, last) = stage_strips();
        let stages: [(&[usize], &Stage, &[&Lag]); 3] = [
            (
                &groups[..],
                &x.group_stage,
                &[&x.lag_sums, &x.lag_stream_sums, &x.lag_solo_sums],
            ),
            (
                &mains[..],
                &x.bus_stage,
                &[&x.lag_groups, &x.lag_fx, &x.lag_solo],
            ),
            (
                &last[..],
                &x.out_stage,
                &[
                    &x.lag_rest,
                    &x.lag_rest_groups,
                    &x.lag_rest_fx,
                    &x.lag_rest_stream,
                ],
            ),
        ];
        for (strips, stage, lags) in stages {
            let Some(n) = most(stage_longest(strips, chains)) else {
                continue;
            };
            for d in stage.dry.iter().chain(&stage.delay) {
                rings.want(d, n);
            }
            for d in lags.iter().flat_map(|l| &l.lines) {
                rings.want(d, self.block + n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoHost;
    impl Inserts for NoHost {
        fn submit(&self, _: u64, _: &[ChainAudio]) {}
        fn take(&self, _: u64, _: Duration) -> Option<Vec<ChainAudio>> {
            None
        }
    }

    /// The desk's change makes none itself: every ring it needs was wanted and made before,
    /// for the first plugins, for a longer chain in every stage, and none when it has room.
    #[test]
    fn a_longer_chain_finds_its_rings_made() {
        let mut d = Desk::new(4);
        let chains =
            |l: u32| BTreeMap::from([(1, l), (GROUP_CHAIN, l), (MAIN_CHAIN, l), (MATRIX_CHAIN, l)]);
        for (step, latency) in [10, 3000, 3000, 9000].into_iter().enumerate() {
            let mut rings = Rings::new(4);
            d.rings_wanted(&chains(latency), &mut rings);
            let wanted = rings.wanted.len();
            rings.make();
            if step == 0 {
                let _ = d.set_plugins_in(Some(Arc::new(NoHost)), chains(latency), &mut rings);
            } else {
                d.set_chains_in(chains(latency), &mut rings);
            }
            assert!(rings.ready.is_empty(), "step {step}: all of them taken");
            assert_eq!(rings.old.len(), wanted, "step {step}: and no other made");
            assert_eq!(wanted == 0, step == 2, "step {step}: {wanted}");
            assert!(
                rings.sends.is_empty(),
                "step {step}: a buffer a chain, taken"
            );
            assert_eq!(d.inserts.outgoing.len(), 4, "step {step}");
            assert_eq!(rings.maps[0].len(), if step == 0 { 0 } else { 4 });
        }
    }
}
