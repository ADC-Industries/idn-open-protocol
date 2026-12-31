//! Plugins on a silent strip asleep: a chain whose strip has been silent for a while isn't
//! sent to the plugin host, which saves its plugins' work and the way there and back. Its
//! strip goes on by the delay it has for a block whose results are late, as long as the
//! chain's latency, so nothing moves in time; the first block with sound is sent as any
//! other, and comes back as it would have. The plugins hold what they had (a filter's or a
//! reverb's memory) and go on from there.
//!
//! Which chains may, and how long their plugins sound on, the desk is told
//! ([`Desk::set_sleepers`]).

use super::*;
use crate::fx::SILENT;
use std::collections::BTreeSet;

/// How long a chain must have given nothing, as well as its strip: an echo's next repeat may
/// come after a gap.
const GIVEN_NOTHING_S: f32 = 1.0;

/// A chain that may sleep.
#[derive(Clone, Copy, Default)]
struct Sleeper {
    /// How long its plugins sound on after their input, samples.
    tail: u32,
    /// How long its strip has been silent, and how long it has given nothing, samples.
    still: u64,
    given_nothing: u64,
    asleep: bool,
}

/// The chains that may sleep, made ready for [`Desk::swap_sleepers`].
#[derive(Default)]
pub struct Sleepers(BTreeMap<u32, Sleeper>);

impl Sleepers {
    /// Those of `tails`: each with how long its plugins sound on after their input, samples.
    pub fn new(tails: &BTreeMap<u32, u32>) -> Sleepers {
        let made = |(&id, &tail): (&u32, &u32)| {
            let c = Sleeper {
                tail,
                ..Sleeper::default()
            };
            (id, c)
        };
        Sleepers(tails.iter().map(made).collect())
    }
}

/// The chains that may sleep, and when they do.
#[derive(Default)]
pub(super) struct Sleep {
    chains: BTreeMap<u32, Sleeper>,
    /// How long a strip is silent first, samples (`None`: no chain sleeps).
    after: Option<u64>,
    /// [`GIVEN_NOTHING_S`], samples.
    given_nothing: u64,
}

fn silent(x: &[f32]) -> bool {
    x.iter().all(|v| v.abs() <= SILENT)
}

impl Sleep {
    /// A block begins, on settings `s` at `hz`; not `live`: no clock runs the desk, and
    /// every chain runs.
    pub(super) fn begin(&mut self, s: &Settings, hz: u32, live: bool) {
        let samples = |secs: f32| (f64::from(secs) * f64::from(hz)) as u64;
        self.after = (live && s.plugins_sleep).then(|| samples(s.plugins_sleep_after_s));
        self.given_nothing = samples(GIVEN_NOTHING_S);
    }

    /// What the chains gave for the block before (a result that didn't come isn't silence).
    pub(super) fn heard<'r>(&mut self, result: &impl Fn(u32) -> Option<&'r ChainAudio>) {
        if self.after.is_none() {
            return;
        }
        for (&id, c) in self.chains.iter_mut().filter(|(_, c)| !c.asleep) {
            c.given_nothing = match result(id) {
                Some(r) if silent(&r.data) => c.given_nothing + u64::from(r.frames),
                _ => 0,
            };
        }
    }

    /// Whether chain `id` (its latency `latency`) sleeps through this block, `chans` its
    /// strip's sound.
    pub(super) fn sleeps(&mut self, id: u32, latency: u32, chans: &[Vec<f32>]) -> bool {
        let Some(c) = self.chains.get_mut(&id) else {
            return false;
        };
        let after = self.after.filter(|_| chans.iter().all(|x| silent(x)));
        let Some(after) = after else {
            (c.still, c.given_nothing, c.asleep) = (0, 0, false);
            return false;
        };
        // (What went in last comes out its latency later, and its tail after that.)
        let after = after.max(u64::from(c.tail) + u64::from(latency));
        c.asleep = c.still >= after && c.given_nothing >= self.given_nothing;
        c.still += chans.first().map_or(0, |x| x.len() as u64);
        c.asleep
    }
}

impl Desk {
    /// The chains that may sleep while their strip is silent, each with how long its plugins
    /// sound on after it, samples; the others always run. Those in `changed` (a plugin or a
    /// setting of it) run again from the next block, and sleep once silent as long as before.
    pub fn set_sleepers(&mut self, tails: &BTreeMap<u32, u32>, changed: &BTreeSet<u32>) {
        self.swap_sleepers(&mut Sleepers::new(tails), changed);
    }

    /// [`Desk::set_sleepers`], the list made before (nothing is allocated or freed here):
    /// the one it had comes back in its place.
    pub fn swap_sleepers(&mut self, made: &mut Sleepers, changed: &BTreeSet<u32>) {
        let chains = &mut self.inserts.sleep.chains;
        for (id, new) in &mut made.0 {
            if let Some(&old) = chains.get(id).filter(|_| !changed.contains(id)) {
                *new = Sleeper {
                    tail: new.tail,
                    ..old
                };
            }
        }
        std::mem::swap(chains, &mut made.0);
    }

    /// The chains asleep now.
    pub fn sleeping(&self) -> Vec<u32> {
        let mut asleep = Vec::new();
        self.sleeping_into(&mut asleep);
        asleep
    }

    /// [`Desk::sleeping`] into a list made before.
    pub fn sleeping_into(&self, asleep: &mut Vec<u32>) {
        let x = &self.inserts;
        asleep.clear();
        asleep.extend(
            x.sleep
                .chains
                .iter()
                .filter(|(id, c)| c.asleep && x.chains.contains_key(*id))
                .map(|(&id, _)| id),
        );
    }
}
