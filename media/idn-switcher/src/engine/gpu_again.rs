//! The GPU tried again after it failed: another compositor made on a thread of its own, on
//! a new device, while the frame clock composes on the CPU; taken by the clock between two
//! frames once it has composed a picture without an error. The waits between the tries grow
//! ([`SwitcherConfig::gpu_retry`]), so a device that keeps failing is tried seldom.
//!
//! The program, the scenes, the mixes and the inputs' filters are made there again. What
//! would have to change its device while it runs goes on from memory, as since the failure,
//! until the switcher starts again: the outputs (a recording's encoder), the preview
//! output and the inputs (they would have to connect again).

use super::*;
use idn_common::backoff::Backoff;
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

/// When the next try is due and what became of the last one. `T`: what a try makes.
pub(super) struct Again<T> {
    waits: Backoff,
    first: Duration,
    /// The longest wait; what works as long has recovered: the waits start afresh.
    most: Duration,
    next: Option<Instant>,
    making: Option<Receiver<Result<T, String>>>,
    /// When the last one made was taken into use.
    taken: Option<Instant>,
}

impl<T> Again<T> {
    /// The `first` wait (zero: never tried again) and the longest.
    pub(super) fn new((first, most): (Duration, Duration)) -> Again<T> {
        let most = most.max(first);
        Again {
            waits: Backoff::new(first, most),
            first,
            most,
            next: None,
            making: None,
            taken: None,
        }
    }

    /// It failed, in use or as it was made: the wait until the next try (`None`: there is
    /// none).
    pub(super) fn failed(&mut self, now: Instant) -> Option<Duration> {
        self.making = None;
        if self
            .taken
            .take()
            .is_some_and(|t| now.saturating_duration_since(t) >= self.most)
        {
            self.waits.reset();
        }
        if self.first.is_zero() {
            return None;
        }
        let wait = self.waits.next();
        self.next = now.checked_add(wait);
        self.next.map(|_| wait)
    }

    /// Whether it is time to make one (then it is under way: give [`making`](Self::making)
    /// what tells of it).
    pub(super) fn due(&mut self, now: Instant) -> bool {
        self.next.take_if(|t| *t <= now).is_some()
    }

    /// A try is under way: what it makes comes from `rx`.
    pub(super) fn making(&mut self, rx: Receiver<Result<T, String>>) {
        self.making = Some(rx);
    }

    /// What the try under way made, once it is there; a thread that ended without a word
    /// has failed. `None`: none under way, or not done yet (it may take long: nothing waits
    /// for it, and no other is begun).
    pub(super) fn made(&mut self, now: Instant) -> Option<Result<T, String>> {
        let got = match self.making.as_ref()?.try_recv() {
            Ok(got) => got,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("its making stopped".into()),
        };
        self.making = None;
        if got.is_ok() {
            self.taken = Some(now);
        }
        Some(got)
    }
}

/// All that the frame clock takes at once, made beforehand (its pipelines take long).
pub(super) struct NewGpu {
    pub(super) gpu: crate::gpu::Gpu,
    /// The drawers of the clock's own scenes (the mixes') and of the scene worker's.
    pub(super) scenes: Option<(crate::gpu_scene::SceneGpu, crate::gpu_scene::SceneGpu)>,
    pub(super) filters: crate::gpu_filter::FilterGpu,
}

impl NewGpu {
    /// On the host's `device`, else on a new one; `Err` too where it can't compose a
    /// picture.
    fn make(
        device: Option<(wgpu::Device, wgpu::Queue)>,
        (w, h): (usize, usize),
        hdr: idn_open_protocol::color::Transfer,
    ) -> Result<NewGpu, String> {
        let mut gpu = gpu_from(None, device, w, h)?;
        if hdr != idn_open_protocol::color::Transfer::Sdr {
            gpu.set_hdr(hdr);
        }
        let scenes = (!idn_common::switches::on("IDN_SWITCHER_SCENES_CPU"))
            .then(|| (gpu.scene_drawer(), gpu.scene_drawer()));
        let filters = gpu.filter_gpu();
        // (Last: it says what the GPU refused since the beginning.)
        gpu.warm_up(w, h)?;
        // (As at the start: what the driver took is given back.)
        idn_common::memory::trim();
        Ok(NewGpu {
            gpu,
            scenes,
            filters,
        })
    }
}

/// Begins a try on a thread of its own. What tells of it.
pub(super) fn begin(sh: &Arc<Shared>) -> Receiver<Result<NewGpu, String>> {
    let (tx, rx) = sync_channel(1);
    let (shared, alive) = (Arc::downgrade(sh), sh.alive.clone());
    let device = sh.cfg.gpu_device.clone();
    let (size, hdr) = ((sh.cfg.width, sh.cfg.height), sh.cfg.hdr);
    let spawned = std::thread::Builder::new()
        .name("idn-switcher-gp".into())
        .spawn(move || {
            // (Let go last: what it made first.)
            let (_alive, tx) = (alive, tx);
            let made = NewGpu::make(device, size, hdr);
            if made.is_ok()
                && let Some(sh) = shared.upgrade()
            {
                into_memory(&sh);
            }
            // (The switcher ended meanwhile: let go here.)
            let _ = tx.send(made);
        });
    if let Err(e) = spawned {
        idn_open_protocol::log::log(&format!("switcher: no thread to make the GPU's ({e})"));
    }
    rx
}

/// The inputs' newest pictures still on the device that failed (a still source's) read into
/// memory where they can be: the new one can't use them, and reading them on the frame
/// clock could hold up a frame.
fn into_memory(sh: &Shared) {
    let inputs = sh.inputs.lock_ok().clone();
    for slot in inputs.values() {
        let Some(old) = slot
            .pics
            .latest
            .lock_ok()
            .clone()
            .filter(|f| f.gpu.is_some())
        else {
            continue;
        };
        let mut f = old.pixels();
        f.hdr16 = old.hdr16.clone();
        let mut latest = slot.pics.latest.lock_ok();
        if latest.as_ref().is_some_and(|l| Arc::ptr_eq(l, &old)) {
            *latest = Some(Arc::new(f));
        }
    }
}

/// What the state says composites, for a compositor on the GPU.
pub(super) fn gpu_label(g: &crate::gpu::Gpu, scenes: bool) -> String {
    let mut label = if gpu_pictures() {
        format!("GPU: {} (SpeedHQ in {:?})", g.name, g.precision())
    } else {
        format!("GPU: {} (SpeedHQ decoded on the CPU)", g.name)
    };
    if scenes {
        label.push_str(" · scenes on the GPU");
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    /// A device that keeps failing is tried at waits that grow to the longest and stay
    /// there; one that worked that long starts them afresh, one that failed sooner doesn't.
    #[test]
    fn the_waits_grow_until_it_has_held() {
        let t0 = Instant::now();
        let mut a = Again::<u8>::new((S(60), S(300)));
        assert!(!a.due(t0), "nothing failed yet");
        let mut now = t0;
        for wait in [60, 120, 240, 300, 300] {
            assert_eq!(a.failed(now), Some(S(wait)));
            assert!(!a.due(now + S(wait - 1)));
            now += S(wait);
            assert!(a.due(now));
            assert!(!a.due(now), "begun once");
        }
        let take = |a: &mut Again<u8>, now| {
            let (tx, rx) = sync_channel(1);
            a.making(rx);
            assert!(a.made(now).is_none(), "not done yet");
            tx.send(Ok(7)).unwrap();
            assert_eq!(a.made(now), Some(Ok(7)));
            assert!(a.made(now).is_none(), "given once");
        };
        take(&mut a, now);
        assert_eq!(a.failed(now + S(299)), Some(S(300)));
        take(&mut a, now);
        assert_eq!(a.failed(now + S(300)), Some(S(60)));
    }

    /// A try whose thread ended without a word has failed; with no first wait none is made.
    #[test]
    fn a_try_that_stopped_has_failed_and_zero_is_never() {
        let now = Instant::now();
        let mut a = Again::<u8>::new((S(1), S(2)));
        let (tx, rx) = sync_channel(1);
        a.making(rx);
        drop(tx);
        assert!(a.made(now).is_some_and(|r| r.is_err()));
        let mut never = Again::<u8>::new((S(0), S(2)));
        assert_eq!(never.failed(now), None);
        assert!(!never.due(now + S(1000)));
    }
}
