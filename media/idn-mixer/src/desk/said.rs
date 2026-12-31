//! What the desk says of itself beside its lock: the settings, its sizes, its plugins'
//! latency and its meters, for all that only read them. The desk itself is the clock
//! thread's, every block; a panel's look at the state, twenty times a second each, took it
//! from under the clock.
//!
//! The desk writes them here itself, in the call that changes them ([`Desk::said`] hands
//! them out): one that looks after a command returned sees what it did.

use super::*;
use idn_common::sync::{BoostMutex, LockOk as _};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// A desk's published values, read without the desk's lock. Its own locks are taken after
/// the desk's, never before it.
pub struct Said {
    /// Held for the swap of the pointer, or its copy, only. (One that lends its holder
    /// the priority of whoever waits: a change waits for it with the desk held, and the
    /// clock may wait for that.)
    settings: BoostMutex<Arc<Settings>>,
    /// The settings' channels.
    channels: AtomicUsize,
    /// Samples a block, desk inputs and outputs: the same for the desk's life.
    block: usize,
    inputs: usize,
    outputs: usize,
    plugin_latency: AtomicU32,
    /// The channels' own stage of plugins alone.
    channel_plugins: AtomicU32,
    /// How late the channels are for their noise suppression, as of the last block.
    denoise_latency: AtomicU32,
    /// How much later the outputs' last stage makes them, as of the last block.
    last_delay: AtomicU32,
    /// The last block's. The clock only ever tries this one: while a reader copies them,
    /// that block's are left out.
    meters: Mutex<Meters>,
}

impl Said {
    /// For a desk with `settings`, `block` samples a block, and `io` its inputs and
    /// outputs; no plugins, its meters to come.
    pub(super) fn new(settings: Arc<Settings>, block: usize, io: (usize, usize)) -> Said {
        Said {
            channels: AtomicUsize::new(settings.channels.len()),
            settings: BoostMutex::new(settings),
            block,
            inputs: io.0,
            outputs: io.1,
            plugin_latency: AtomicU32::new(0),
            channel_plugins: AtomicU32::new(0),
            denoise_latency: AtomicU32::new(0),
            last_delay: AtomicU32::new(0),
            meters: Mutex::default(),
        }
    }

    /// New settings, the ones before given back. (The desk still holds those too as it
    /// calls this: dropping them here frees nothing.)
    pub(super) fn put_settings(&self, s: Arc<Settings>) -> Arc<Settings> {
        self.channels.store(s.channels.len(), Ordering::Release);
        std::mem::replace(&mut *self.settings.lock_ok(), s)
    }

    /// All the stages' plugins, and the channels' stage of them.
    pub(super) fn put_plugin_latency(&self, all: u32, channels: usize) {
        self.plugin_latency.store(all, Ordering::Release);
        self.channel_plugins.store(
            u32::try_from(channels).unwrap_or(u32::MAX),
            Ordering::Release,
        );
    }

    pub(super) fn put_denoise_latency(&self, samples: usize) {
        self.denoise_latency.store(
            u32::try_from(samples).unwrap_or(u32::MAX),
            Ordering::Release,
        );
    }

    pub(super) fn put_last_delay(&self, samples: usize) {
        self.last_delay.store(
            u32::try_from(samples).unwrap_or(u32::MAX),
            Ordering::Release,
        );
    }

    /// The meters as they are now, unless a reader has them: the next block's then.
    /// Nothing is made or freed once they have been put here (a desk's meters keep their
    /// sizes).
    pub(super) fn put_meters(&self, m: &Meters) {
        if let Some(mut said) = self.meters.try_lock_ok() {
            said.copy_from(m);
        }
    }

    /// The settings now, shared.
    pub fn settings(&self) -> Arc<Settings> {
        self.settings.lock_ok().clone()
    }

    /// As [`Desk::block`].
    pub fn block(&self) -> usize {
        self.block
    }

    /// As [`Desk::io`]: desk inputs and outputs.
    pub fn io(&self) -> (usize, usize) {
        (self.inputs, self.outputs)
    }

    /// As [`Desk::shape`]: channels and desk outputs.
    pub fn shape(&self) -> (usize, usize) {
        (self.channels.load(Ordering::Acquire), self.outputs)
    }

    /// As [`Desk::plugin_latency`].
    pub fn plugin_latency(&self) -> u32 {
        self.plugin_latency.load(Ordering::Acquire)
    }

    /// As [`Desk::denoise_latency`], as of the last block.
    pub fn denoise_latency(&self) -> usize {
        self.denoise_latency.load(Ordering::Acquire) as usize
    }

    /// As [`Desk::last_delay`], as of the last block.
    pub fn last_delay(&self) -> usize {
        self.last_delay.load(Ordering::Acquire) as usize
    }

    /// How late a channel's sound is at the end of its processing, in samples, as of the
    /// last block: the first of [`Desk::export_latency`].
    pub fn channels_latency(&self) -> usize {
        self.denoise_latency() + self.channel_plugins.load(Ordering::Acquire) as usize
    }

    /// The meters as of the last block (the one before it, if another reader had them as
    /// it ended), copied.
    pub fn meters(&self) -> Meters {
        self.meters.lock_ok().clone()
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

    fn agree(d: &Desk, what: &str) {
        let said = d.said();
        assert!(Arc::ptr_eq(&said.settings(), &d.settings_arc()), "{what}");
        assert_eq!(said.block(), d.block(), "{what}");
        assert_eq!(said.io(), d.io(), "{what}");
        assert_eq!(said.shape(), d.shape(), "{what}");
        assert_eq!(said.plugin_latency(), d.plugin_latency(), "{what}");
        assert_eq!(said.channels_latency(), d.export_latency().0, "{what}");
    }

    fn block_of(d: &mut Desk, level: f32) {
        let block = d.block();
        let mut out = vec![vec![0.0; block]; d.io().1];
        d.process(&[vec![level; block]], &mut out);
    }

    /// What is said is what the desk has, from its making and after each change of it.
    #[test]
    fn what_is_said_follows_the_desk() {
        for block in BLOCKS {
            agree(&Desk::with_block(6, 10, 12, block), "made");
        }
        let mut d = Desk::new(4);
        let said = d.said();
        let mut s = d.settings().clone();
        s.channels[1].fader = -7.0;
        d.set(s.clone(), false);
        agree(&d, "set");
        assert_eq!(said.settings().channels[1].fader, -7.0);
        s.channels[1].fader = -8.0;
        drop(d.set_normalised(s.clone(), true));
        agree(&d, "set, normalised");
        s.channels[1].fader = -9.0;
        drop(d.set_normalised_with(s.clone(), false, Prepared::default()));
        agree(&d, "set, prepared");
        assert_eq!(said.settings().channels[1].fader, -9.0);
        let chains = |l: u32| BTreeMap::from([(MAIN_CHAIN, l)]);
        let _ = d.set_plugins(Some(Arc::new(NoHost)), chains(100));
        assert_eq!(said.plugin_latency() as usize, d.block() + 100);
        agree(&d, "plugins");
        d.set_chains_in(chains(300), &mut Rings::default());
        assert_eq!(said.plugin_latency() as usize, d.block() + 300);
        agree(&d, "a longer chain");
        // On a channel: its stage's too.
        d.set_chains_in(
            BTreeMap::from([(channel_chain(0), 20), (MAIN_CHAIN, 100)]),
            &mut Rings::default(),
        );
        assert_eq!(said.channels_latency(), d.block() + 20);
        agree(&d, "a channel's chain");
        // With noise suppression on a channel, that once, not twice.
        let mut s = d.settings().clone();
        s.channels[0].denoise = true;
        d.set(s, false);
        block_of(&mut d, 0.25);
        assert_eq!(
            said.channels_latency(),
            idn_dsp::denoise::LATENCY + d.block() + 20
        );
        agree(&d, "noise suppression");
        let _ = d.set_plugins(None, BTreeMap::new());
        assert_eq!(said.plugin_latency(), 0);
        agree(&d, "no plugins");
        // Fewer channels in the settings: the shape with them. (Last: a desk processes
        // only settings of its own shape.)
        let mut s = d.settings().clone();
        s.channels.truncate(3);
        drop(d.set_normalised(s, false));
        assert_eq!(said.shape().0, 3);
        agree(&d, "another shape");
    }

    /// The settings a change replaced are given back whole: what is said keeps none of
    /// them, so they are freed where the caller drops them.
    #[test]
    fn the_settings_before_are_the_callers_to_free() {
        let mut d = Desk::new(2);
        let s = d.settings().clone();
        let mut old = d.set_normalised(s, false);
        assert!(Arc::get_mut(&mut old).is_some());
    }

    /// Each block's meters are there as it ends; while a reader has them the block goes on
    /// without waiting, and the next one's are there.
    #[test]
    fn meters_are_said_each_block_and_never_waited_for() {
        let mut d = Desk::new(2);
        let said = d.said();
        assert_eq!(
            said.meters().channel_in.len(),
            2,
            "there before a block ran"
        );
        let peak = |m: &Meters| m.channel_in[0].peak;
        block_of(&mut d, 0.25);
        assert!(peak(&said.meters()) > 0.2);
        assert_eq!(peak(&said.meters()), peak(d.meters()));
        // (Held on this thread: a block that waited for it would never end.)
        let held = said.meters.lock_ok();
        let before = peak(&held);
        block_of(&mut d, 0.75);
        assert_eq!(peak(&held), before, "left out");
        assert!(peak(d.meters()) > before);
        drop(held);
        block_of(&mut d, 0.75);
        assert_eq!(peak(&said.meters()), peak(d.meters()));
        // Copied into the lists there are: nothing made.
        let at = said.meters.lock_ok().outputs.as_ptr();
        block_of(&mut d, 0.75);
        assert_eq!(said.meters.lock_ok().outputs.as_ptr(), at);
    }

    /// The integrated loudness started again is said at once.
    #[test]
    fn loudness_started_again_is_said() {
        let mut d = Desk::new(1);
        d.metering.meters.lufs_i = -20.0;
        d.said.put_meters(&d.metering.meters);
        assert_eq!(d.said().meters().lufs_i, -20.0);
        d.reset_loudness();
        assert_eq!(d.said().meters().lufs_i, -144.0);
    }

    /// Read over and over while they change: always settings that were set, whole, and
    /// never older ones than read before.
    #[test]
    fn a_reader_sees_only_settings_that_were_set() {
        let mut d = Desk::new(4);
        let said = d.said();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            let reader = sc.spawn(|| {
                let mut last = 0.0f32;
                loop {
                    let ended = done.load(Ordering::Acquire);
                    let s = said.settings();
                    let f = s.channels[0].fader;
                    assert!(s.channels.iter().all(|c| c.fader == f), "of two changes");
                    assert!(f <= last, "{f} after {last}");
                    assert_eq!(said.shape().0, 4);
                    last = f;
                    if ended {
                        return last;
                    }
                }
            });
            for k in 1..=300 {
                let mut s = d.settings().clone();
                for c in &mut s.channels {
                    c.fader = -(k as f32) / 10.0;
                }
                drop(d.set_normalised(s, false));
            }
            done.store(true, Ordering::Release);
            assert_eq!(reader.join().unwrap(), -30.0);
        });
    }
}
