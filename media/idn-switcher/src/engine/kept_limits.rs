//! How much memory delayed pictures may take, and who pays where that isn't enough: what the
//! switcher was started with ([`SwitcherConfig`]), what was set since
//! ([`Switcher::set_delay_memory`]), and what of it is in force.

use super::*;
use crate::service::state_schema as t;
use std::sync::atomic::AtomicUsize;

/// The least that may be set, MiB: a few pictures of 2160p.
const LEAST_MB: u32 = 64;

/// The most all inputs keep on a GPU whose memory isn't known, MiB; else this part of it.
const TOTAL_UNKNOWN_MB: usize = 1024;
const TOTAL_PART: u64 = 4;

/// The memory delayed pictures may take, and who pays where it isn't enough
/// ([`Switcher::set_delay_memory`]). As a change: what is `None` stays as it is, and a figure of 0
/// is the one the switcher was started with again. As it is set
/// ([`Switcher::delay_memory`]): `None` is as the switcher was started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DelayMemory {
    /// Delayed pictures are kept whole at the cost of the program's frames
    /// ([`SwitcherConfig::delays_whole`]).
    pub whole: Option<bool>,
    /// [`SwitcherConfig::held_mb`].
    pub held_mb: Option<u32>,
    /// [`SwitcherConfig::delay_mb`].
    pub delay_mb: Option<u32>,
    /// [`SwitcherConfig::kept_gpu_mb`].
    pub gpu_mb: Option<u32>,
    /// [`SwitcherConfig::kept_gpu_total_mb`].
    pub gpu_total_mb: Option<u32>,
}

impl DelayMemory {
    /// This with `change` made to it.
    fn with(self, change: DelayMemory) -> DelayMemory {
        let mb = |is: Option<u32>, new: Option<u32>| match new {
            None => is,
            Some(0) => None,
            new => new,
        };
        DelayMemory {
            whole: change.whole.or(self.whole),
            held_mb: mb(self.held_mb, change.held_mb),
            delay_mb: mb(self.delay_mb, change.delay_mb),
            gpu_mb: mb(self.gpu_mb, change.gpu_mb),
            gpu_total_mb: mb(self.gpu_total_mb, change.gpu_total_mb),
        }
    }
}

/// See the top of the file. What is in force is read without a lock.
pub(super) struct KeptLimits {
    /// As the switcher was started.
    start: DelayMemory,
    /// This machine's memory, bytes, where it is known.
    machine: Option<u64>,
    /// As it was set since, and the memory of the GPU, bytes, once that is known.
    set: Mutex<(DelayMemory, Option<u64>)>,
    whole: AtomicBool,
    /// Bytes: an input's pictures held for its own picture delay; those kept for its delay inputs;
    /// what of all those is on the GPU; and that of all inputs together.
    held: AtomicUsize,
    delay: AtomicUsize,
    each: AtomicUsize,
    total: AtomicUsize,
}

impl KeptLimits {
    pub(super) fn of(cfg: &SwitcherConfig) -> KeptLimits {
        let limits = KeptLimits {
            start: DelayMemory {
                whole: Some(delays_whole_set(cfg)),
                held_mb: cfg.held_mb,
                delay_mb: cfg.delay_mb,
                gpu_mb: cfg.kept_gpu_mb,
                gpu_total_mb: cfg.kept_gpu_total_mb,
            },
            machine: idn_common::machine::memory().map(|m| m.0),
            set: Mutex::default(),
            whole: AtomicBool::new(false),
            held: AtomicUsize::new(0),
            delay: AtomicUsize::new(0),
            each: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
        };
        limits.in_force(DelayMemory::default(), None);
        limits
    }

    /// Delayed pictures are kept whole, at the cost of the program's frames.
    pub(super) fn whole(&self) -> bool {
        self.whole.load(Ordering::Relaxed)
    }

    /// The most an input's pictures held for its own picture delay take, bytes.
    pub(super) fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    /// The most an input's pictures kept for its delay inputs take, bytes (`usize::MAX`: no limit).
    pub(super) fn delay(&self) -> usize {
        self.delay.load(Ordering::Relaxed)
    }

    /// The most an input's kept pictures take on the GPU, and those of all together, bytes.
    pub(super) fn each(&self) -> usize {
        self.each.load(Ordering::Relaxed)
    }

    pub(super) fn total(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    /// As it was set.
    pub(super) fn set(&self) -> DelayMemory {
        self.set.lock_ok().0
    }

    /// Takes `change`: whether there is more room on the GPU now. Refused, and nothing of it taken, where a
    /// figure is out of its range; not where it was `saved`, perhaps with another GPU: what is in
    /// force never goes past what there is.
    pub(super) fn change(&self, change: DelayMemory, saved: bool) -> Result<bool, String> {
        let mut set = self.set.lock_ok();
        if !saved {
            self.check(change, set.1)?;
        }
        set.0 = set.0.with(change);
        Ok(self.in_force(set.0, set.1))
    }

    /// The pictures are on a GPU with `bytes` of memory (`None`: not known). Whether there is more
    /// room there for that.
    #[cfg(feature = "gpu")]
    pub(super) fn on_card(&self, bytes: Option<u64>) -> bool {
        let mut set = self.set.lock_ok();
        set.1 = bytes;
        self.in_force(set.0, set.1)
    }

    /// Puts `set` in force, on a GPU of `card` bytes; whether there is more room there now.
    fn in_force(&self, set: DelayMemory, card: Option<u64>) -> bool {
        let of = self.start;
        let whole = set.whole.or(of.whole).unwrap_or(false);
        self.whole.store(whole, Ordering::Relaxed);
        let here = self.machine.map_or(usize::MAX, |b| b as usize);
        let there = card.map_or(usize::MAX, |b| most_of(b) as usize);
        let held = held_bytes_most(set.held_mb.or(of.held_mb)).min(here);
        self.held.store(held, Ordering::Relaxed);
        let delay = match delay_bytes_most(set.delay_mb.or(of.delay_mb)) {
            usize::MAX => usize::MAX,
            bytes => bytes.min(here),
        };
        self.delay.store(delay, Ordering::Relaxed);
        let each = gpu_bytes_most(set.gpu_mb.or(of.gpu_mb)).min(there);
        let total = gpu_total_most(set.gpu_total_mb.or(of.gpu_total_mb), card).min(there);
        let mut higher = false;
        for (limit, new) in [(&self.each, each), (&self.total, total)] {
            higher |= limit.swap(new, Ordering::Relaxed) < new;
        }
        higher
    }

    /// The highest that may be set, MiB, for the memory here and for the GPU's, and what those
    /// are of.
    fn highest(&self, card: Option<u64>) -> [(u32, &'static str); 2] {
        let mb = |bytes: u64| u32::try_from(bytes >> 20).unwrap_or(u32::MAX).max(LEAST_MB);
        let here = match self.machine {
            Some(bytes) => (mb(bytes), "this machine's memory"),
            None => (1 << 20, "this machine's memory isn't known"),
        };
        let there = match card {
            Some(bytes) => (mb(most_of(bytes)), "three quarters of the GPU's memory"),
            None => here,
        };
        [here, there]
    }

    /// Why `change` can't be.
    fn check(&self, change: DelayMemory, card: Option<u64>) -> Result<(), String> {
        let [here, there] = self.highest(card);
        for (name, mb, (highest, of)) in [
            ("held_mb", change.held_mb, here),
            ("delay_mb", change.delay_mb, here),
            ("gpu_mb", change.gpu_mb, there),
            ("gpu_total_mb", change.gpu_total_mb, there),
        ] {
            if let Some(mb) = mb.filter(|mb| *mb != 0 && !(LEAST_MB..=highest).contains(mb)) {
                return Err(format!(
                    "{name}: {LEAST_MB} to {highest} MiB ({of}), or 0 for what the switcher was \
                     started with, not {mb}"
                ));
            }
        }
        Ok(())
    }

    /// As the state has it, but for the late frames.
    pub(super) fn state(&self) -> t::DelayMemory {
        let (set, card) = *self.set.lock_ok();
        let [here, there] = self.highest(card);
        let gpu = cfg!(feature = "gpu");
        let mb = |bytes: usize| (bytes >> 20) as u32;
        t::DelayMemory {
            whole: self.whole(),
            held_mb: mb(self.held()),
            delay_mb: Some(self.delay()).filter(|n| *n != usize::MAX).map(mb),
            gpu_mb: gpu.then(|| mb(self.each())),
            gpu_total_mb: gpu.then(|| mb(self.total())),
            set: t::DelayMemorySet {
                held_mb: set.held_mb,
                delay_mb: set.delay_mb,
                gpu_mb: set.gpu_mb,
                gpu_total_mb: set.gpu_total_mb,
            },
            lowest_mb: LEAST_MB,
            highest_mb: here.0,
            gpu_highest_mb: gpu.then_some(there.0),
            late_frames: 0,
            late_ago_s: None,
        }
    }
}

/// What of a GPU's memory delayed pictures may be given: the program is made in the rest.
fn most_of(card: u64) -> u64 {
    card / 4 * 3
}

/// Delayed pictures are kept whole at the program's cost: `cfg`
/// ([`SwitcherConfig::delays_whole`]), or `IDN_SWITCHER_DELAYS_WHOLE`.
pub(super) fn delays_whole_set(cfg: &SwitcherConfig) -> bool {
    cfg.delays_whole || idn_common::switches::on("IDN_SWITCHER_DELAYS_WHOLE")
}

/// The memory an input's held pictures may take at most, bytes: `set` MiB
/// ([`SwitcherConfig::held_mb`]), else `IDN_SWITCHER_HELD_MB`'s, 64 or more; else 2048.
fn held_bytes_most(set: Option<u32>) -> usize {
    let mb = bytes_set(set, "IDN_SWITCHER_HELD_MB");
    mb.map_or(2048 << 20, |bytes| bytes.max((LEAST_MB as usize) << 20))
}

/// The memory the pictures of an input kept for the delay inputs that show it may take at
/// most, bytes: `set` MiB ([`SwitcherConfig::delay_mb`]), else `IDN_SWITCHER_DELAY_MB`'s, 64
/// or more; else as much as the delays need.
fn delay_bytes_most(set: Option<u32>) -> usize {
    let mb = bytes_set(set, "IDN_SWITCHER_DELAY_MB");
    mb.map_or(usize::MAX, |bytes| bytes.max((LEAST_MB as usize) << 20))
}

/// The memory on the GPU an input's kept pictures may take, bytes: `set` MiB
/// ([`SwitcherConfig::kept_gpu_mb`]), else `IDN_SWITCHER_KEPT_GPU_MB`'s; else 512.
fn gpu_bytes_most(set: Option<u32>) -> usize {
    bytes_set(set, "IDN_SWITCHER_KEPT_GPU_MB").unwrap_or(512 << 20)
}

/// And those of all inputs together: `set` MiB ([`SwitcherConfig::kept_gpu_total_mb`]), else
/// `IDN_SWITCHER_KEPT_GPU_TOTAL_MB`'s; else a quarter of the memory of the GPU, `card` bytes
/// where that is known.
fn gpu_total_most(set: Option<u32>, card: Option<u64>) -> usize {
    bytes_set(set, "IDN_SWITCHER_KEPT_GPU_TOTAL_MB").unwrap_or_else(|| {
        card.map_or(TOTAL_UNKNOWN_MB << 20, |bytes| {
            (bytes / TOTAL_PART) as usize
        })
    })
}

/// `set` MiB, else those of the switch `name`, as bytes.
fn bytes_set(set: Option<u32>, name: &str) -> Option<usize> {
    let mb = set.map(|n| n as usize).or_else(|| {
        let v = idn_common::switches::value(name)?;
        v.trim().parse::<usize>().ok()
    })?;
    Some(mb.min(1 << 20) << 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    /// On a machine with 16 GiB.
    fn limits(cfg: &SwitcherConfig) -> KeptLimits {
        KeptLimits {
            machine: Some(16 << 30),
            ..KeptLimits::of(cfg)
        }
    }

    /// The total by what is set, by the GPU's memory, and where that isn't known.
    #[test]
    fn the_total_by_the_gpus_memory() {
        assert_eq!(gpu_bytes_most(Some(512)), 512 * MIB);
        assert_eq!(gpu_total_most(Some(300), Some(8 << 30)), 300 * MIB);
        assert_eq!(gpu_total_most(None, Some(8 << 30)), 2048 * MIB);
        assert_eq!(gpu_total_most(None, None), 1024 * MIB);
        assert_eq!(delay_bytes_most(Some(1)), 64 * MIB);
        assert_eq!(held_bytes_most(Some(1)), 64 * MIB);
        assert_eq!(held_bytes_most(Some(3000)), 3000 * MIB);
    }

    /// The memory for an input's own picture delay, set while its pictures are held: with less than
    /// the delay takes it is cut short at once, with enough it is whole again.
    #[test]
    fn a_held_delay_has_the_memory_set_at_once() {
        let (sw, inputs, ids) = taken_out("HeldSet", (320, 180), |sw| {
            vec![sw.add_input("Camera", Source::Feed).unwrap()]
        });
        let camera = &inputs[&ids[0]];
        camera.pics.hold_ms.store(2000, Ordering::Relaxed);
        // (One of 3 MiB or more, a hundred of them in 2 s.)
        let f = Arc::new(Frame::solid(1920, 1080, Ycc::WHITE));
        let from = Instant::now() + Duration::from_secs(3600);
        let comes = |k: u32| {
            let at = from + Duration::from_millis(20) * k;
            let new = New::plain(Some(f.clone()), Some(f.clone()), at);
            put(camera, new, at, &mut Gone::new());
            held_now(camera)
        };
        let set = |held_mb: u32| {
            let change = DelayMemory {
                held_mb: Some(held_mb),
                ..Default::default()
            };
            sw.set_delay_memory(change).unwrap();
        };
        let held = (0..150)
            .map(comes)
            .fold(None, |_, k| Some(k))
            .expect("some");
        assert!(
            (99..=101).contains(&held.0) && held.1 > 256 * MIB,
            "{held:?}"
        );
        assert!(cut_by(camera).is_none());
        set(128);
        assert!(comes(150).1 <= 128 * MIB);
        assert_eq!(cut_by(camera), Some(CutBy::Memory));
        assert!((151..300).map(comes).all(|held| held.1 <= 128 * MIB));
        set(1024);
        let held = (300..450)
            .map(comes)
            .fold(None, |_, k| Some(k))
            .expect("some");
        assert!((99..=101).contains(&held.0), "{held:?}");
    }

    /// What is set is in force at once, each part by itself; 0 is as the switcher was started; and
    /// it is said whether there is more room than before.
    #[test]
    fn what_is_set_is_in_force_until_it_is_taken_back() {
        let l = limits(&SwitcherConfig {
            kept_gpu_mb: Some(256),
            kept_gpu_total_mb: Some(700),
            held_mb: Some(1500),
            delay_mb: Some(4096),
            ..Default::default()
        });
        let now = |l: &KeptLimits| (l.delay() / MIB, l.each() / MIB, l.total() / MIB, l.whole());
        assert_eq!(now(&l), (4096, 256, 700, false));
        assert_eq!(l.held(), 1500 * MIB);
        let set = |change: DelayMemory| l.change(change, false);
        let gpu = |mb: u32| DelayMemory {
            gpu_mb: Some(mb),
            ..Default::default()
        };
        assert_eq!(set(gpu(1000)), Ok(true));
        assert_eq!(now(&l), (4096, 1000, 700, false));
        let more = DelayMemory {
            whole: Some(true),
            held_mb: Some(3000),
            delay_mb: Some(128),
            gpu_total_mb: Some(600),
            ..Default::default()
        };
        assert_eq!(set(more), Ok(false), "less room on the GPU");
        assert_eq!(l.held(), 3000 * MIB);
        assert_eq!(now(&l), (128, 1000, 600, true));
        let as_set = DelayMemory {
            gpu_mb: Some(1000),
            ..more
        };
        assert_eq!(l.set(), as_set);
        assert_eq!(set(gpu(0)), Ok(false));
        assert_eq!(now(&l), (128, 256, 600, true));
        assert_eq!(l.set(), more);
    }

    /// Nothing is set past what there is, and the refusal says what may be; nothing of a refused
    /// change is taken. What was saved with a larger GPU is held to this one's.
    #[cfg(feature = "gpu")]
    #[test]
    fn nothing_goes_past_what_there_is() {
        let l = limits(&SwitcherConfig::default());
        let gpu = |mb: u32| DelayMemory {
            whole: Some(true),
            gpu_mb: Some(mb),
            ..Default::default()
        };
        // (Its memory isn't known: no more than the machine's.)
        assert!(l.change(gpu(16 * 1024 + 1), false).is_err());
        assert!(l.on_card(Some(8 << 30)), "a quarter of it for all");
        let e = l.change(gpu(6145), false).unwrap_err();
        assert!(
            e.starts_with("gpu_mb: 64 to 6144 MiB (three quarters of"),
            "{e}"
        );
        assert!(l.change(gpu(63), false).is_err());
        assert!(!l.whole() && l.set() == DelayMemory::default());
        let delay = DelayMemory {
            delay_mb: Some(16 * 1024 + 1),
            ..Default::default()
        };
        assert!(
            l.change(delay, false)
                .unwrap_err()
                .contains("this machine's")
        );
        let held = DelayMemory {
            held_mb: Some(16 * 1024 + 1),
            ..Default::default()
        };
        assert!(
            l.change(held, false)
                .unwrap_err()
                .starts_with("held_mb: 64 to 16384 MiB")
        );
        assert_eq!(l.change(gpu(6144), false), Ok(true));
        assert_eq!(l.each(), 6144 * MIB);
        l.on_card(Some(4 << 30));
        assert_eq!((l.each(), l.total()), (3072 * MIB, 1024 * MIB));
        assert_eq!(l.change(gpu(9000), true), Ok(false));
        assert_eq!((l.each(), l.state().gpu_mb), (3072 * MIB, Some(3072)));
        assert_eq!(l.state().set.gpu_mb, Some(9000));
    }
}
