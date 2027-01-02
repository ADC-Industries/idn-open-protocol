//! The GPU tried again after it failed: another compositor made on a thread of its own, on
//! a new device, while the frame clock composes on the CPU; taken by the clock between two
//! frames once it has composed a picture without an error. The waits between the tries grow
//! ([`SwitcherConfig::gpu_retry`]), so a device that keeps failing is tried seldom.
//!
//! The program, the scenes, the mixes, the inputs' SpeedHQ and their filters are made
//! there again, and an input that connects from then on keeps its pictures there. What would
//! have to change its device while it runs goes on from memory, as since the failure, until
//! the switcher starts again: the outputs (a recording's encoder), the preview output, and
//! what a connected input decodes or takes from this machine (until it connects again).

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
    /// What trying linear mixing there found, where the setting asks for it (§S.9).
    pub(super) tried: Option<mixing_choice::Tried>,
}

impl NewGpu {
    /// On the host's `device`, else on a new one; `Err` too where it can't compose a
    /// picture.
    fn make(
        device: Option<(wgpu::Device, wgpu::Queue)>,
        (w, h): (usize, usize),
        hdr: idn_open_protocol::color::Transfer,
        trying: Option<mixing_choice::Trying>,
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
        let tried = trying.map(|t| t.run(&gpu.seed()));
        // (As at the start: what the driver took is given back.)
        idn_common::memory::trim();
        Ok(NewGpu {
            gpu,
            scenes,
            filters,
            tried,
        })
    }
}

/// Begins a try on a thread of its own. What tells of it.
pub(super) fn begin(sh: &Arc<Shared>) -> Receiver<Result<NewGpu, String>> {
    let (tx, rx) = sync_channel(1);
    let (shared, alive) = (Arc::downgrade(sh), sh.alive.clone());
    let device = sh.cfg.gpu_device.clone();
    let (size, hdr) = ((sh.cfg.width, sh.cfg.height), sh.cfg.hdr);
    let mixing = sh.state.lock_ok().mixing;
    let trying = mixing_choice::Trying::of(&sh.cfg, &mixing);
    let spawned = std::thread::Builder::new()
        .name("idn-switcher-gp".into())
        .spawn(move || {
            // (Let go last: what it made first.)
            let (_alive, tx) = (alive, tx);
            let made = NewGpu::make(device, size, hdr, trying);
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

/// The inputs' pictures still on the device that failed (a still source's, those a delay
/// holds) read into memory where they can be: the new one can't use them, and reading them on
/// the frame clock could hold up a frame.
fn into_memory(sh: &Shared) {
    let inputs = sh.inputs.lock_ok().clone();
    for slot in inputs.values() {
        change_pictures(slot, on_gpu, here);
    }
}

/// The program's inputs whose pictures were on the GPU as that failed. Until each has a newer
/// picture in this memory, and a frame more (for a scene drawn of them ahead of it), the program
/// goes on with the frame last sent: made of pictures that can't be read, it was black for a
/// frame or two.
#[derive(Default)]
pub(super) struct AfterLoss {
    /// Those inputs, each with its picture's number.
    were: BTreeMap<u32, u64>,
    /// How long that is waited for at the most.
    until: Option<Instant>,
    /// All had one at the last frame.
    there: bool,
}

impl AfterLoss {
    /// The GPU has failed in the frame of `pics`, with `on_air` on the program. `is`: whether a
    /// picture is there.
    pub(super) fn lost(
        &mut self,
        on_air: &std::collections::BTreeSet<u32>,
        pics: &Pictures,
        until: Instant,
        is: impl Fn(&Frame) -> bool,
    ) {
        let there = |p: &&Picked| p.pic.as_deref().is_some_and(&is);
        let were = on_air.iter().filter_map(|id| pics.get(*id)).filter(there);
        *self = AfterLoss {
            were: were.map(|p| (p.slot.id, p.seq)).collect(),
            until: Some(until),
            there: false,
        };
    }

    /// Whether the frame of `pics` isn't made, `on_air` being on the program at `now`.
    pub(super) fn holds(
        &mut self,
        on_air: &std::collections::BTreeSet<u32>,
        pics: &Pictures,
        now: Instant,
        is: impl Fn(&Frame) -> bool,
    ) -> bool {
        let Some(until) = self.until else {
            return false;
        };
        let old = |p: &Picked| {
            self.were.get(&p.slot.id) == Some(&p.seq) || p.pic.as_deref().is_some_and(&is)
        };
        let waits = on_air.iter().filter_map(|id| pics.get(*id)).any(old);
        let done = !waits && (self.there || self.were.is_empty());
        self.there = !waits;
        if done || now >= until {
            *self = AfterLoss::default();
            return false;
        }
        true
    }
}

/// Whether some of a picture's samples are on the GPU.
pub(super) fn on_gpu(f: &Frame) -> bool {
    f.gpu.is_some() || matches!(&f.original, Some(o) if !in_memory(o))
}

fn in_memory(o: &crate::frame::Original) -> bool {
    matches!(o.samples, crate::frame::Samples::Here(_))
}

/// Picture `f` with its samples here; `None`: it can't be read, and isn't `needed` (one that
/// is has the last one read in its place).
pub(super) fn here(f: &Frame, needed: bool) -> Option<Frame> {
    if let Some(mut made) = f.pixels_read() {
        // (All its bits, where they can be read too: its 8 stand for them otherwise.)
        made.original = f.original_here().unwrap_or(None);
        return Some(made);
    }
    if !needed {
        return None;
    }
    let mut made = f.pixels();
    made.original = f.original.clone().filter(|o| in_memory(o));
    Some(made)
}

/// Every picture of an input of which `is` says so made another by `make` (told whether the
/// input can't do without it: the one shown, and the last that came, which is all a stopped
/// source has), in its place in the store; one `make` has none for goes.
pub(super) fn change_pictures(
    slot: &Slot,
    is: impl Fn(&Frame) -> bool,
    make: impl Fn(&Frame, bool) -> Option<Frame>,
) {
    let those = slot.pics.store.lock_ok().those(is);
    // (Once one can't be read, none of a lost device's can: only those needed are tried.)
    let mut lost = false;
    for (old, needed) in those {
        let new = (needed || !lost).then(|| make(&old, needed)).flatten();
        lost |= new.is_none();
        let mut gone = Gone::new();
        let mut kept = slot.pics.store.lock_ok();
        kept.change(&old, new.map(Arc::new).as_ref(), &mut gone);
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

    /// After the GPU is lost the program stays at its last frame until all it shows has come
    /// again, and a frame more; not for ever where a source has stopped, and not at all where
    /// nothing of it was on the GPU.
    #[test]
    fn the_program_waits_for_pictures_a_lost_gpu_took() {
        let (_sw, inputs, ids) = taken_out("AfterLoss", (320, 180), |sw| {
            let add = |n| sw.add_input(n, Source::Feed).unwrap();
            vec![add("Camera"), add("Title"), add("Beside")]
        });
        let [camera, title, beside] = ids[..] else {
            panic!("three inputs")
        };
        let grey = |y| Arc::new(Frame::solid(320, 180, Ycc(y, 128, 128)));
        // (Bright pictures are on the GPU.)
        let is = |f: &Frame| f.y()[0] > 100;
        let period = Duration::from_millis(40);
        let t0 = Instant::now() + S(3600);
        let at = |k: u32| t0 + period * k;
        let come = |id: u32, y, k| {
            let frame = (at(k), period);
            store_for(&inputs[&id], grey(y), frame, None);
        };
        let pics = |k| Pictures::pick(&inputs, at(k), period);
        for (id, y) in [(camera, 200), (title, 50), (beside, 200)] {
            come(id, y, 0);
        }
        let on_air = std::collections::BTreeSet::from([camera, title]);
        let mut after = AfterLoss::default();
        assert!(!after.holds(&on_air, &pics(0), at(0), is), "never lost");
        after.lost(&on_air, &pics(0), at(12), is);
        assert!(after.holds(&on_air, &pics(0), at(0), is));
        // (One more comes there, made before its source knew.)
        come(camera, 210, 1);
        assert!(after.holds(&on_air, &pics(1), at(1), is));
        come(camera, 60, 2);
        assert!(after.holds(&on_air, &pics(2), at(2), is), "a frame more");
        assert!(!after.holds(&on_air, &pics(3), at(3), is));
        assert!(!after.holds(&on_air, &pics(4), at(4), is));
        // Its source has stopped: the longest wait.
        come(camera, 220, 5);
        after.lost(&on_air, &pics(5), at(8), is);
        let held = (5..12).map(|k| after.holds(&on_air, &pics(k), at(k), is));
        let held: Vec<bool> = held.collect();
        assert_eq!(held, [true, true, true, false, false, false, false]);
        // The title alone on the program.
        let on_air = std::collections::BTreeSet::from([title]);
        after.lost(&on_air, &pics(12), at(20), is);
        assert!(!after.holds(&on_air, &pics(12), at(12), is));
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
