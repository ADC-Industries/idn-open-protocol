//! Smaller pictures for receivers on this machine (`machine/2`, §E.26): each size they ask
//! for has a set of rings of its own, pictures only, beside the full picture's. A picture
//! is scaled once and put in once, however many take that size; nothing is encoded.

use super::*;

/// The pictures a set of a smaller size's rings holds: their size, and one in this many of
/// the source's (`x_idn_every`, §E.16.2; 1: all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SmallKey {
    pub(super) size: (usize, usize),
    pub(super) every: u32,
}

/// An output's rings for smaller sizes, each there while a receiver holds it.
#[derive(Default)]
pub(super) struct SmallSets(Mutex<Vec<(SmallKey, std::sync::Weak<MachineRings>)>>);

impl SmallSets {
    /// The rings for `key`: those there, or new ones.
    pub(super) fn get(&self, key: SmallKey) -> Arc<MachineRings> {
        let mut sets = self.0.lock_ok();
        sets.retain(|(_, s)| s.strong_count() > 0);
        let there = sets.iter().find(|(k, _)| *k == key);
        if let Some(s) = there.and_then(|(_, s)| s.upgrade()) {
            return s;
        }
        let s = Arc::new(MachineRings::default());
        sets.push((key, Arc::downgrade(&s)));
        s
    }

    /// Whether one of them is of use with the source's pictures on the GPU.
    #[cfg(feature = "gpu")]
    pub(super) fn want_gpu(&self) -> bool {
        let sets: Vec<_> = {
            let sets = self.0.lock_ok();
            sets.iter().filter_map(|(_, s)| s.upgrade()).collect()
        };
        sets.iter().any(|s| s.wants_gpu())
    }

    /// [`MachineRings::let_go_gpu`] of each.
    #[cfg(feature = "gpu")]
    pub(super) fn let_go_gpu(&self) -> Vec<LeftGpu> {
        let sets: Vec<_> = {
            let sets = self.0.lock_ok();
            sets.iter().filter_map(|(_, s)| s.upgrade()).collect()
        };
        sets.iter().map(|s| s.let_go_gpu()).collect()
    }
}

/// The source's pictures a smaller size's rings were offered, for one in N of them.
#[derive(Debug, Default)]
pub(super) struct Making {
    /// The newest one's number as sent, how many there were, and whether it goes in.
    last: u64,
    seen: u64,
    kept: bool,
}

impl Making {
    /// Whether picture `number` goes in, of which one in `every` does: the same answer for
    /// every receiver's thread that asks for it. (Counted here: the numbers count every
    /// picture sent, also those that aren't offered here.) Never one older than the newest.
    pub(super) fn look(&mut self, number: u64, every: u32) -> bool {
        if number > self.last {
            self.last = number;
            self.kept = self.seen.is_multiple_of(u64::from(every.max(1)));
            self.seen += 1;
        }
        number == self.last && self.kept
    }
}

/// How a receiver gets the smaller pictures it asked for, for what the output needs its
/// pictures as (`Sender::samples_wanted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum SmallWay {
    /// None asked for, or not there yet and still from the full picture's rings.
    Full = 0,
    /// Over the connection, though its sound may come through the rings.
    Connection = 1,
    /// Through a smaller size's rings, scaled from the picture's samples.
    Samples = 2,
    /// Through them, shrunk on the GPU.
    Gpu = 3,
}

impl SmallWay {
    pub(super) fn of(client: &ClientShared) -> SmallWay {
        match client.small_way.load(Ordering::Relaxed) {
            1 => SmallWay::Connection,
            2 => SmallWay::Samples,
            3 => SmallWay::Gpu,
            _ => SmallWay::Full,
        }
    }

    pub(super) fn set(self, client: &ClientShared) {
        client.small_way.store(self as u8, Ordering::Relaxed);
    }
}

impl MachineRings {
    /// Where picture `number` is, if it was put in or came too late to be.
    pub(super) fn had(&self, number: u64) -> Option<InRing> {
        let m = self.rings.lock_ok();
        if let Some(&(_, seq)) = m.pictures_written.iter().find(|e| e.0 == number) {
            return Some(InRing::At(seq));
        }
        let newer = m.pictures_written.back().is_some_and(|e| e.0 > number);
        newer.then_some(InRing::Stale)
    }

    /// Whether there are pictures to offer a receiver.
    pub(super) fn has_pictures(&self) -> bool {
        self.rings.lock_ok().pic.is_some()
    }

    /// Whether these rings are of use with pictures on the GPU: the GPU ring isn't made
    /// yet (the next such picture makes it, and it is offered), or a receiver reads it.
    #[cfg(feature = "gpu")]
    pub(super) fn wants_gpu(&self) -> bool {
        if !self.is_live() {
            return false;
        }
        let m = self.rings.lock_ok();
        !m.gpu_failed && (m.gpu.is_none() || m.gpu_takers > 0)
    }

    /// Whether picture `number` is in the GPU ring (not one whose copy wasn't done in time).
    #[cfg(feature = "gpu")]
    fn has_gpu(&self, number: u64) -> bool {
        let m = self.rings.lock_ok();
        m.gpu_written.iter().any(|e| e.number == number)
    }

    /// Whether the GPU ring can't be used (another account's GPU, a size the GPU doesn't
    /// shrink to): the pictures go in from their samples.
    pub(super) fn off_gpu(&self) -> bool {
        #[cfg(feature = "gpu")]
        let off = self.rings.lock_ok().gpu_failed;
        #[cfg(not(feature = "gpu"))]
        let off = true;
        off
    }
}

impl EncodeCache {
    /// `f`'s picture at `key`'s size put in `set`, that size's rings: scaled and written
    /// once however many receivers ask, and only every `key.every`-th one (the others are
    /// [`InRing::Stale`]). `No`: not in the rings, over the connection.
    pub(super) fn small_picture(
        &self,
        set: &MachineRings,
        f: &Arc<MediaFrame>,
        key: SmallKey,
    ) -> InRing {
        let Some(number) = self.machine.number_of(f) else {
            return InRing::Stale;
        };
        // Held until it is in: the other receivers' threads wait here for it, and find it.
        let mut making = set.making.lock_ok();
        if let Some(there) = set.had(number) {
            return there;
        }
        if !making.look(number, key.every) {
            return InRing::Stale;
        }
        let (w, h) = key.size;
        // A reader takes the planes to be sized as the layout has them.
        let sizes: Vec<(usize, usize)> = scaled_sizes(f, w, h)
            .iter()
            .map(|&(w, h)| (w as usize, h as usize))
            .collect();
        if sizes != f.fourcc.plane_sizes(w, h) {
            return InRing::No;
        }
        let on_gpu = self.small_on_gpu(set, f, key, number, sizes.len());
        // The samples only for those that read them.
        let read = set.rings.lock_ok().cpu_takers > 0;
        // (Samples still to be read from where they are: read here, for those alone. Ones
        // taken back before that: this picture is left out, as one that came too late.)
        let samples_go = read || !on_gpu;
        if samples_go && !f.planes.bring() && f.planes.is_later() {
            return InRing::Stale;
        }
        let planes: Arc<Vec<Plane>> = if f.samples_missing() || !samples_go {
            Arc::new(crate::picture::sizes_only(&sizes))
        } else {
            self.scaled.planes_for(f, w, h)
        };
        let small = Arc::new(MediaFrame {
            fourcc: f.fourcc,
            width: w,
            height: h,
            planes: planes.into(),
            color: f.color,
            frame_rate: f.frame_rate,
            timecode: f.timecode,
            timestamp: f.timestamp,
            metadata: f.metadata.clone(),
            // (Says that the source is above 8 bits; these rings carry 8.)
            precise: f.precise.clone(),
            ..Default::default()
        });
        set.put(number, &small, None)
    }

    /// `f`'s picture shrunk on the GPU into `set`'s GPU ring as frame `number`, while the
    /// ring is of use. Whether it is there. A size the GPU doesn't shrink to is said once:
    /// from the samples from then on.
    #[cfg(feature = "gpu")]
    fn small_on_gpu(
        &self,
        set: &MachineRings,
        f: &Arc<MediaFrame>,
        key: SmallKey,
        number: u64,
        planes: usize,
    ) -> bool {
        if f.gpu.is_none() || !set.wants_gpu() {
            return false;
        }
        // (Before the GPU: should the application give another one meanwhile, a failure on
        // this one isn't held against that.)
        let turn = set.rings.lock_ok().gpu_turn;
        let Some(hand) = self.gpu.hand_for(f) else {
            return false;
        };
        let (w, h) = key.size;
        match self.scaled.gpu_for(&self.gpu, &hand, f, w, h) {
            Some(p) if p.planes.len() == planes => {
                // (These rings carry 8 bits, here as in memory: whether their receivers take
                // 16 there isn't kept.)
                let src = (&*p.buffer, p.desc.depth);
                let most = crate::picture::Depth::Eight;
                if !set.put_gpu(number, &hand, src, &p.planes, most) {
                    return false;
                }
                // (On a receiver's own thread: the copy is waited for here, and the
                // samples go in where it isn't done in time.)
                set.settle(number);
                set.has_gpu(number)
            }
            _ => {
                set.gpu_fails(turn);
                false
            }
        }
    }

    #[cfg(not(feature = "gpu"))]
    fn small_on_gpu(
        &self,
        _: &MachineRings,
        _: &Arc<MediaFrame>,
        _: SmallKey,
        _: u64,
        _: usize,
    ) -> bool {
        false
    }
}
