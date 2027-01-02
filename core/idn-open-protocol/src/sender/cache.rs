//! The output's encodes, shared by its receivers: SpeedHQ (on the CPU, and on the GPU
//! where the picture is there), scaled pictures, sound, and this machine's rings (§E.26,
//! §E.27). The parts and their lock order: [`EncodeCache`].

use super::queue::next_generation;
use super::*;
use crate::picture::Depth;

impl ShqCache {
    const MAX: usize = 16;

    /// The payload for `key`, encoded by `enc` the first time (outside the lock: other
    /// pictures are encoded meanwhile, and others asking for this one wait for it); no
    /// key: encoded for this receiver alone. An empty payload (nothing could be encoded) is
    /// not kept: a picture that stays keeps its key, and would stay black until it changed.
    pub(super) fn get_or_encode(
        &self,
        key: Option<CacheKey>,
        enc: impl FnOnce() -> Vec<u8>,
    ) -> Arc<Vec<u8>> {
        let Some(key) = key else {
            self.encodes.fetch_add(1, Ordering::Relaxed);
            return Arc::new(enc());
        };
        let cell = {
            let mut e = self.entries.lock_ok();
            match e.iter().find(|(k, _)| *k == key) {
                Some((_, c)) => c.clone(),
                None => {
                    if e.len() >= Self::MAX {
                        e.remove(0);
                    }
                    let c = Arc::new(std::sync::OnceLock::new());
                    e.push((key, c.clone()));
                    c
                }
            }
        };
        // Outside the cache lock: other pictures are encoded meanwhile.
        let payload = cell
            .get_or_init(|| {
                self.encodes.fetch_add(1, Ordering::Relaxed);
                Arc::new(enc())
            })
            .clone();
        if payload.is_empty() {
            self.entries
                .lock_ok()
                .retain(|(_, c)| !Arc::ptr_eq(c, &cell));
        }
        payload
    }

    /// SpeedHQ pictures encoded so far.
    pub(super) fn encodes(&self) -> u64 {
        self.encodes.load(Ordering::Relaxed)
    }
}

impl Sizes {
    /// The smaller sizes an output's pictures are made in at once.
    pub(super) const MOST: usize = 8;
    /// A size nobody asked for this long makes room for another.
    const KEPT: Duration = Duration::from_secs(5);

    /// The size a receiver that asks for `asked` gets: that, while fewer than [`MOST`]
    /// others are made; else the largest of those that is no larger, or the smallest.
    ///
    /// [`MOST`]: Self::MOST
    pub(super) fn given(&self, asked: (u32, u32)) -> (u32, u32) {
        let mut made = self.0.lock_ok();
        made.retain(|(s, at)| *s == asked || at.elapsed() < Self::KEPT);
        if let Some(m) = made.iter_mut().find(|(s, _)| *s == asked) {
            m.1 = Instant::now();
            return asked;
        }
        if made.len() < Self::MOST {
            made.push((asked, Instant::now()));
            return asked;
        }
        let area = |s: &(u32, u32)| u64::from(s.0) * u64::from(s.1);
        let sizes = || made.iter().map(|(s, _)| *s);
        sizes()
            .filter(|s| s.0 <= asked.0 && s.1 <= asked.1)
            .max_by_key(area)
            .or_else(|| sizes().min_by_key(area))
            .unwrap_or(asked)
    }
}

impl ScaledPictures {
    /// `f` scaled to `w` × `h`, computed once however many receivers ask.
    pub(super) fn planes_for(&self, f: &Arc<MediaFrame>, w: usize, h: usize) -> Arc<Vec<Plane>> {
        self.planes
            .get_or_init(f, (w, h), || Arc::new(scaled(f, w, h)))
    }

    /// `f`'s picture on the GPU (`gpu`'s, which is `hand`) shrunk there to `w` × `h` (its
    /// planes sized as [`scaled`](super::frames::scaled) sizes them, by whole factors), once
    /// per frame and size however many receivers take it; `None` where it can't be (another
    /// factor, no GPU): the CPU scales it, from its samples.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_for(
        &self,
        gpu: &GpuShq,
        hand: &crate::gpu::GpuHandIn,
        f: &Arc<MediaFrame>,
        w: usize,
        h: usize,
    ) -> Option<crate::gpu::GpuPicture> {
        let pic = f.gpu.as_ref()?;
        let sizes = super::frames::scaled_sizes(f, w, h);
        let n = sizes.len().min(pic.planes.len());
        if !crate::gpu::PlaneShrink::fits_any(&pic.planes[..n], &sizes[..n]) {
            return None;
        }
        self.gpu.get_or_init(f, (w, h), || {
            let shrink = {
                let mut s = self.shrink.lock_ok();
                let key = crate::gpu::device_key(&hand.device);
                if s.as_ref().is_none_or(|(k, _)| key.is_none() || *k != key) {
                    *s = Some((key, Arc::new(crate::gpu::PlaneShrink::new(&hand.device))));
                }
                s.as_ref().expect("made above").1.clone()
            };
            let out = shrink.run(hand, pic, &sizes[..n]);
            if out.is_none() {
                // Pictures with their samples again for a while (the CPU scales them).
                gpu.missed_now();
            }
            out
        })
    }
}

impl SoundCache {
    /// `f`'s sound as a receiver taking it as `key` gets it, encoded once however many
    /// receivers take it that way (`enc` the first time).
    pub(super) fn sent_for(
        &self,
        f: &Arc<MediaFrame>,
        key: AudioKey,
        enc: impl FnOnce() -> Option<Bytes>,
    ) -> Option<Bytes> {
        self.sent.get_or_init(f, key, enc)
    }

    /// The AAC that the sound with `content_id` came as, while it is among the latest.
    pub(super) fn coded_for(
        &self,
        content_id: Option<u64>,
    ) -> Option<Arc<crate::codec::CodedAudio>> {
        let id = content_id?;
        let c = self.coded.lock_ok();
        c.iter().find(|(k, _)| *k == id).map(|(_, a)| a.clone())
    }

    /// `coded` kept as the AAC of the sound with content id `id` (the latest 64).
    pub(super) fn keep_coded(&self, id: u64, coded: crate::codec::CodedAudio) {
        let mut c = self.coded.lock_ok();
        c.push_back((id, Arc::new(coded)));
        while c.len() > 64 {
            c.pop_front();
        }
    }
}

/// Frames' numbers kept for this machine's rings by default (`IDN_MACHINE_NUMBERS`): a
/// receiver's thread further behind than this many frames finds its frame unnumbered and
/// leaves it out of the rings (stale). (Pictures: the sound is put in by one thread, and
/// needs none.) Only this process's memory: not part of the rings' shared layout.
const RING_NUMBERS: usize = 2048;

/// The fewest and the most `IDN_MACHINE_NUMBERS` may set (each look-up walks the table).
const RING_NUMBERS_MIN: usize = 64;
const RING_NUMBERS_MAX: usize = 16384;

/// The longest a receiver's thread waits for the GPU to copy a picture into its ring.
#[cfg(feature = "gpu")]
const GPU_COPY_LIMIT: Duration = Duration::from_secs(2);

/// Frames' numbers kept: `IDN_MACHINE_NUMBERS` (64-16384), else [`RING_NUMBERS`]; read
/// once per process.
fn ring_numbers() -> usize {
    static KEPT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| {
        ring_numbers_from(idn_common::switches::value("IDN_MACHINE_NUMBERS").as_deref())
    })
}

/// [`ring_numbers`] from the setting's text, if any.
fn ring_numbers_from(v: Option<&str>) -> usize {
    v.and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(RING_NUMBERS, |n| {
            n.clamp(RING_NUMBERS_MIN, RING_NUMBERS_MAX)
        })
}

impl MachineRings {
    /// Receivers on this machine may use the rings now.
    pub(super) fn is_live(&self) -> bool {
        self.live.load(Ordering::Relaxed)
    }

    /// Numbers `f` as sent while receivers on this machine may use the rings.
    pub(super) fn number(&self, f: &Arc<MediaFrame>) {
        if !self.is_live() {
            return;
        }
        let mut n = self.numbers.lock_ok();
        n.0 += 1;
        let number = n.0;
        let most = ring_numbers();
        while n.1.len() >= most {
            n.1.pop_front();
        }
        n.1.push_back((Arc::downgrade(f), Arc::as_ptr(f) as usize, number));
    }

    /// `f`'s number as sent; `None` if it came before the rings were wanted, or is far
    /// behind.
    pub(super) fn number_of(&self, f: &Arc<MediaFrame>) -> Option<u64> {
        let addr = Arc::as_ptr(f) as usize;
        let n = self.numbers.lock_ok();
        n.1.iter()
            .rev()
            .find(|(w, a, _)| *a == addr && w.upgrade().is_some_and(|x| Arc::ptr_eq(&x, f)))
            .map(|e| e.2)
    }

    /// `f`'s picture in this output's picture ring for receivers on this machine (§E.26),
    /// written once however many receivers ask, and never after a newer one; a ring too
    /// small for it is replaced by a larger one (a new generation, offered again). Its
    /// 16-bit planes go in beside the 8-bit ones while a receiver wants them, unless every
    /// reader takes it from the GPU ring in 16 bits.
    ///
    /// On a receiver's own thread: a copy of it on the GPU is waited for here, not on the
    /// application's thread.
    pub(super) fn picture(&self, f: &Arc<MediaFrame>) -> InRing {
        #[cfg(feature = "gpu")]
        if let Some(number) = self.number_of(f) {
            self.settle(number);
        }
        self.picture_by(f, None)
    }

    /// The copies on the GPU of the pictures up to `number` waited for ([`GPU_COPY_LIMIT`])
    /// and their slots stamped, then the receivers told of pictures put in the picture
    /// ring meanwhile. A copy that isn't done in time is never read as its picture.
    #[cfg(feature = "gpu")]
    pub(super) fn settle(&self, number: u64) {
        let _settling = self.settling.lock_ok();
        loop {
            // (Taken out one by one: the application's thread notes the next ones meanwhile.)
            let copy = {
                let mut m = self.rings.lock_ok();
                let due = m.gpu_pending.front().is_some_and(|c| c.at.number <= number);
                if due { m.gpu_pending.pop_front() } else { None }
            };
            let Some(copy) = copy else {
                break;
            };
            let done = copy.work.wait(GPU_COPY_LIMIT);
            self.stamp(&copy, done);
        }
        let mut m = self.rings.lock_ok();
        let mut newest = None;
        while let Some(&(n, seq)) = m.unrung.front()
            && n <= number
        {
            m.unrung.pop_front();
            newest = Some(seq);
        }
        if let Some(seq) = newest {
            m.ring_the_bell(seq);
        }
    }

    /// Stamps `copy`'s slot as holding its picture (`done`), or as holding none.
    #[cfg(feature = "gpu")]
    fn stamp(&self, copy: &GpuCopy, done: bool) {
        if let Some(stamp) = copy.control.gpu_stamp(copy.at.slot as usize) {
            // (Not when the slot has been given to a later picture meanwhile.)
            let _ = stamp.compare_exchange(
                copy.at.gseq * 2 + 1,
                if done { copy.at.gseq * 2 } else { 0 },
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
        if !done {
            crate::log::log("machine: a picture on the GPU wasn't copied in time");
            self.rings.lock_ok().gpu_written.retain(|e| *e != copy.at);
        }
    }

    /// This GPU can't be used for the rings: not tried again, unless another was given since
    /// they were at `turn`.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_fails(&self, turn: u64) {
        let mut m = self.rings.lock_ok();
        m.gpu_failed |= m.gpu_turn == turn;
    }

    /// The application has another GPU, or none: the GPU ring goes, and whether the GPU can
    /// share is asked anew. (What went may have to be waited for: [`LeftGpu::done`].)
    #[cfg(feature = "gpu")]
    pub(super) fn let_go_gpu(&self) -> LeftGpu {
        let mut m = self.rings.lock_ok();
        let there = m.gpu.is_some();
        let rings = there.then(|| m.change_gpu(None));
        m.gpu_turn = next_generation();
        m.gpu_failed = false;
        LeftGpu {
            _rings: rings,
            copies: std::mem::take(&mut m.gpu_pending),
        }
    }

    /// As [`picture`](Self::picture), `f`'s planes having their sizes only and `fill`
    /// writing their samples (see [`Sender::send_filled`]).
    pub(super) fn picture_by(
        &self,
        f: &Arc<MediaFrame>,
        fill: Option<&mut crate::machine::PlaneFill>,
    ) -> InRing {
        let Some(number) = self.number_of(f) else {
            return InRing::Stale;
        };
        self.put(number, f, fill)
    }

    /// `f`'s picture put in the picture ring as frame `number`
    /// ([`picture_by`](Self::picture_by)).
    pub(super) fn put(
        &self,
        number: u64,
        f: &Arc<MediaFrame>,
        fill: Option<&mut crate::machine::PlaneFill>,
    ) -> InRing {
        // The pictures one after another; `rings` only to look and to note, not for the
        // copy (a sound block waited for a whole picture).
        let _putting = self.putting.lock_ok();
        let mut m = self.rings.lock_ok();
        if let Some(&(_, seq)) = m.pictures_written.iter().find(|e| e.0 == number) {
            return InRing::At(seq);
        }
        if m.pictures_written.back().is_some_and(|e| e.0 > number) {
            return InRing::Stale;
        }
        // (8 bits not made yet: by their sizes, and made only once they are to be written.)
        let eight = if fill.is_some() || !f.planes.is_made() {
            let samples: usize = f.planes.sizes().iter().map(|(w, h)| w * h).sum();
            crate::machine::PIC_HEAD + samples + f.metadata.as_deref().map_or(0, str::len)
        } else {
            crate::machine::picture_bytes(&f.planes, f.metadata.as_deref())
        };
        // Its slot in the GPU ring, what the samples there are kept in, and whether it came
        // with more than 8 bits.
        #[cfg(feature = "gpu")]
        let there = m.gpu_written.iter().find(|e| e.number == number);
        #[cfg(feature = "gpu")]
        let gpu = there.map(|e| ((e.slot, e.gseq), e.depth, e.deep));
        #[cfg(feature = "gpu")]
        let turn = m.gpu_turn;
        #[cfg(not(feature = "gpu"))]
        let gpu: Option<((u32, u64), Depth, bool)> = None;
        let gpu_depth = gpu.map_or(Depth::Eight, |g| g.1);
        // Every reader has its 16 bits there: none are copied here.
        let all_sixteen = gpu_depth == Depth::Sixteen && m.cpu_takers == 0;
        // (Not when they would make it larger than a slot may be.)
        let precise = f.precise.as_deref().map(Vec::as_slice).filter(|v| {
            fill.is_none()
                && m.precise_users > 0
                && !all_sixteen
                && crate::machine::slot_can_hold(eight + crate::machine::precise_bytes(v))
        });
        let need = eight + precise.map_or(0, crate::machine::precise_bytes);
        let (ring, new) = match m.pic.clone().filter(|r| r.fits(need)) {
            Some(r) => (r, false),
            // A larger one, made with the rings free too.
            None => {
                drop(m);
                let Ok(r) =
                    crate::machine::Ring::create("idn-machine-p", need, crate::machine::PIC_SLOTS)
                else {
                    return InRing::No;
                };
                m = self.rings.lock_ok();
                (Arc::new(r), true)
            }
        };
        if m.control().is_none() {
            return InRing::No;
        }
        // Every reader takes it on the GPU: its samples aren't copied here at all.
        let gpu_only = gpu.is_some() && m.cpu_takers == 0 && precise.is_none();
        // Its samples were to be read from the GPU's memory, which a newer picture has by now:
        // it came too late. (A ring just made is offered with the next.)
        if fill.is_none() && f.planes.taken_back() && !gpu_only {
            return InRing::Stale;
        }
        // No samples to write for those that read them here (a picture on the GPU only).
        if fill.is_none() && f.samples_missing() && !gpu_only {
            if new {
                // (Offered all the same: a receiver reading it is what makes the samples
                // wanted.)
                m.pic = Some(ring);
                m.generation = next_generation();
            }
            return InRing::No;
        }
        m.pic_seq += 1;
        let seq = m.pic_seq;
        drop(m);
        // Samples still in memory the GPU wrote: from there straight into the slot while only
        // receivers of this ring want them, else into this memory once for everyone. On this
        // receiver's thread, and with the rings free.
        let later = fill.is_none() && !gpu_only && f.planes.is_later();
        let straight = f.planes.straight().filter(|_| later);
        if later && straight.is_none() && !f.planes.bring() {
            return InRing::Stale;
        }
        // (Written nowhere, or read into the slot: 8 bits aren't made for their sizes.)
        let sizes;
        let planes: &[Plane] = if straight.is_some() || (gpu_only && !f.planes.is_made()) {
            sizes = crate::picture::sizes_only(&f.planes.sizes());
            &sizes
        } else {
            &f.planes
        };
        let parts = crate::machine::Parts {
            fourcc: f.fourcc,
            width: f.width,
            height: f.height,
            frame_rate: f.frame_rate,
            timecode: f.timecode,
            timestamp: f.timestamp,
            planes,
            precise,
            high_precision: f.precise.is_some() || gpu.is_some_and(|g| g.2),
            metadata: f.metadata.as_deref(),
            gpu: gpu.map(|g| g.0),
            gpu_depth,
            gpu_only,
        };
        let put = match (fill, straight) {
            (Some(fill), _) => crate::machine::put_picture_filled(&ring, seq, &parts, fill),
            (None, Some(from)) => {
                crate::machine::put_picture_filled(&ring, seq, &parts, |p| from.read(p))
            }
            (None, None) => crate::machine::put_picture(&ring, seq, &parts),
        };
        let mut m = self.rings.lock_ok();
        // (The numbers began again: the last receiver went meanwhile, and the rings with
        // it. Nothing else counts pictures while this one is put in.)
        if m.pic_seq != seq {
            return InRing::No;
        }
        // (Its first picture is in a GPU ring that went meanwhile: it would be looked for in
        // the next one.)
        #[cfg(feature = "gpu")]
        if new && gpu.is_some() && m.gpu_turn != turn {
            return InRing::No;
        }
        // A new ring is there for the receivers from its first picture on.
        if new {
            m.pic = Some(ring);
            m.generation = next_generation();
        }
        if !put {
            // (Taken back just before it was read: too late, as above.)
            return if straight.is_some() {
                InRing::Stale
            } else {
                InRing::No
            };
        }
        // While its copy on the GPU isn't done, the receivers are told by the first
        // receiver's thread that takes it on (`settle`).
        #[cfg(feature = "gpu")]
        let waits = m.gpu_pending.iter().any(|c| c.at.number == number);
        #[cfg(not(feature = "gpu"))]
        let waits = false;
        if waits {
            if m.unrung.len() >= 8 {
                m.unrung.pop_front();
            }
            m.unrung.push_back((number, seq));
        } else {
            m.ring_the_bell(seq);
        }
        if m.pictures_written.len() >= 8 {
            m.pictures_written.pop_front();
        }
        m.pictures_written.push_back((number, seq));
        if precise.is_some() {
            if m.precise_written.len() >= 8 {
                m.precise_written.pop_front();
            }
            m.precise_written.push_back(seq);
        }
        InRing::At(seq)
    }

    /// Whether picture `seq` of the ring, one of the last few, has its 16-bit planes there.
    pub(super) fn has_precise(&self, seq: u64) -> bool {
        self.rings.lock_ok().precise_written.contains(&seq)
    }

    /// Whether picture `seq` of the ring, one of the last few, is in the GPU ring in 16 bits.
    #[cfg(feature = "gpu")]
    pub(super) fn has_sixteen_on_gpu(&self, seq: u64) -> bool {
        let m = self.rings.lock_ok();
        let number = m.pictures_written.iter().find(|e| e.1 == seq).map(|e| e.0);
        m.gpu_written
            .iter()
            .any(|e| Some(e.number) == number && e.depth == Depth::Sixteen)
    }

    /// Whether `f`'s picture, or a later one, may be in the GPU ring in 16 bits: a receiver
    /// that takes 8 there, counted just now, isn't told to read from `f`'s on. (The next
    /// picture put in has 8 for it.)
    #[cfg(feature = "gpu")]
    pub(super) fn sixteen_from(&self, f: &Arc<MediaFrame>) -> bool {
        let number = self.number_of(f).unwrap_or_default();
        let last = self.rings.lock_ok().gpu_sixteen;
        last > 0 && last >= number
    }

    /// `f`'s sound put in this output's sound ring (§E.26): its number there, and the
    /// generation that ring came with. Called once for each block, by the thread that sends
    /// the output's sound and nobody else. `None`: not there (no ring yet, or a block too
    /// large for it): the ring it needs is asked for, which a receiver's own thread makes
    /// ([`ready_sound`](Self::ready_sound)), and the block goes over the connections. (One too
    /// large for any ring does for good.)
    ///
    /// Where the blocks became so short that the ring holds too little of them, one with more
    /// slots is asked for too, once this one is full of those. They go into it until then.
    pub(super) fn sound(&self, f: &MediaFrame) -> Option<(u64, u64)> {
        let need =
            crate::machine::sound_bytes(&f.audio, f.metadata.as_deref(), f.account.is_some());
        let samples = f.audio.first().map_or(0, |c| c.len());
        let wanted = crate::machine::sound_ring(need, samples, f.sample_rate);
        let ask = || {
            if let Some((bytes, slots)) = wanted {
                let ring = ((bytes as u64) << 16) | slots as u64;
                self.sound_need.fetch_max(ring, Ordering::Relaxed);
            }
        };
        let mut m = self.rings.lock_ok();
        let ring = m.sound.clone().filter(|r| r.fits(need));
        let Some((ring, control)) = ring.zip(m.control.clone()) else {
            ask();
            return None;
        };
        m.sound_short = if wanted.is_some_and(|(_, slots)| slots > ring.slots()) {
            m.sound_short + 1
        } else {
            0
        };
        if m.sound_short >= ring.slots() {
            m.sound_short = 0;
            ask();
        }
        m.sound_seq += 1;
        let seq = m.sound_seq;
        if !crate::machine::put_sound(
            &ring,
            seq,
            f.sample_rate,
            f.timecode,
            f.timestamp,
            &f.audio,
            f.metadata.as_deref(),
            f.account.as_ref(),
        ) {
            return None;
        }
        control.publish(true, seq);
        Some((seq, m.sound_since))
    }

    /// Whether a block of sound found no ring that holds it.
    pub(super) fn sound_wanted(&self) -> bool {
        self.sound_need.load(Ordering::Relaxed) > 0
    }

    /// Makes the sound ring a block asked for ([`sound`](Self::sound)), a new generation. On
    /// a receiver's own thread: shared memory is never made on the sound's.
    pub(super) fn ready_sound(&self) {
        if !self.sound_wanted() {
            return;
        }
        // (Several receivers' threads come for the same one.)
        let _one = self.making_sound.lock_ok();
        let asked = self.sound_need.swap(0, Ordering::Relaxed);
        let (bytes, slots) = ((asked >> 16) as usize, (asked & 0xffff) as usize);
        let old = {
            let m = self.rings.lock_ok();
            m.sound.as_ref().map(|r| (r.slot_bytes(), r.slots()))
        };
        if bytes == 0 || old.is_some_and(|o| o.0 >= bytes && o.1 >= slots) {
            return;
        }
        // With what the one before held too, where there is room for both: a source whose block
        // length varies has one ring soon, not another at each turn.
        let (bytes, slots) = old
            .map(|o| (o.0.max(bytes), o.1.max(slots)))
            .filter(|both| both.0 * both.1 <= crate::machine::MAX_SOUND_RING)
            .unwrap_or((bytes, slots));
        let Ok(ring) = crate::machine::Ring::with_slots("idn-machine-a", bytes, slots) else {
            return;
        };
        let _old = {
            let mut m = self.rings.lock_ok();
            // (The last receiver went meanwhile: nobody to make it for.)
            if m.users == 0 || m.control().is_none() {
                return;
            }
            m.generation = next_generation();
            m.sound_since = m.generation;
            m.sound_short = 0;
            m.sound.replace(Arc::new(ring))
        };
    }

    /// `f`'s picture, which the application has on its GPU (`gpu`'s) in `src` (planes
    /// `from`, and what their samples are kept in), copied into this output's GPU ring for
    /// receivers on this machine that take it there (§E.27): handed to the GPU, not waited
    /// for. The application may use `src` again as soon as this returns (the GPU keeps the
    /// order of what it is given).
    /// The ring is made while receivers on this machine may use the rings (so it is in
    /// their offer); pictures go in once one of them takes them on the GPU.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_picture(
        &self,
        gpu: &GpuShq,
        f: &Arc<MediaFrame>,
        src: (&wgpu::Buffer, Depth),
        from: &[crate::gpu::PlaneAt],
    ) {
        if !self.is_live() {
            return;
        }
        let Some(number) = self.number_of(f) else {
            return;
        };
        let Some(hand) = gpu.hand_for(f) else {
            return;
        };
        self.put_gpu(number, &hand, src, from, Depth::Sixteen);
    }

    /// The picture in `src` (planes `from`, on `hand`'s GPU) put in the GPU ring as frame
    /// `number` ([`gpu_picture`](Self::gpu_picture)). Whether it is there, or on its way:
    /// to be waited for ([`settle`](Self::settle)) before a receiver is told of it.
    ///
    /// The ring is made on that GPU for the picture's own depth, `most` at most, and offered
    /// so; the picture goes in with 16 bits while every receiver that reads there takes them,
    /// else rounded to 8.
    #[cfg(feature = "gpu")]
    pub(super) fn put_gpu(
        &self,
        number: u64,
        hand: &crate::gpu::GpuHandIn,
        (src, src_depth): (&wgpu::Buffer, Depth),
        from: &[crate::gpu::PlaneAt],
        most: Depth,
    ) -> bool {
        let sizes: Vec<(u32, u32)> = from.iter().map(|p| (p.width, p.height)).collect();
        let bytes = |depth| crate::gpu::slot_layout(&sizes, depth).1;
        // (One too large for a slot in 16 bits goes in 8.)
        let sixteen = (src_depth, most) == (Depth::Sixteen, Depth::Sixteen)
            && bytes(Depth::Sixteen) <= crate::gpu::MAX_SLOT_BYTES;
        let offered = if sixteen {
            Depth::Sixteen
        } else {
            Depth::Eight
        };
        let need = bytes(offered);
        let device = crate::gpu::device_key(&hand.device);
        let (ring, at, control) = {
            let fits = |r: &Arc<crate::gpu::GpuRing>| {
                r.is_on(device)
                    && r.slot_bytes() >= need
                    && (!sixteen || r.depth() == Depth::Sixteen)
            };
            let (failed, there, turn) = {
                let m = self.rings.lock_ok();
                (m.gpu_failed, m.gpu.as_ref().is_some_and(fits), m.gpu_turn)
            };
            if failed {
                return false;
            }
            if !there {
                // (Made with the rings free: their lock is the sound's too.)
                match crate::gpu::GpuRing::create(hand, need, offered) {
                    Ok(r) => {
                        let _old = {
                            let mut m = self.rings.lock_ok();
                            // (The application's GPU is another now.)
                            if m.gpu_turn != turn {
                                return false;
                            }
                            m.change_gpu(Some(Arc::new(r)))
                        };
                    }
                    Err(e) => {
                        crate::log::log(&format!(
                            "machine: pictures on the GPU: {e}; through shared memory"
                        ));
                        self.gpu_fails(turn);
                        return false;
                    }
                }
            }
            let mut m = self.rings.lock_ok();
            if m.gpu_takers == 0 {
                return false;
            }
            let Some(control) = m.control() else {
                return false;
            };
            // Every slot still being copied into (no receiver's thread came by, or the GPU
            // is far behind): a slot whose copy is done is stamped here, without waiting;
            // with none done this picture isn't put there.
            if m.gpu_pending.len() >= crate::gpu::GPU_SLOTS {
                if !m.gpu_pending.front().is_some_and(|c| c.work.done()) {
                    return false;
                }
                if let Some(copy) = m.gpu_pending.pop_front() {
                    // (Takes no lock for one that is done.)
                    self.stamp(&copy, true);
                }
            }
            m.gpu_seq += 1;
            let gseq = m.gpu_seq;
            let all = m.gpu_takers_sixteen == m.gpu_takers;
            let depth = if sixteen && all {
                // (Noted here, with the takers looked at: one counted after this sees it.)
                m.gpu_sixteen = number;
                Depth::Sixteen
            } else {
                Depth::Eight
            };
            let at = InGpuRing {
                number,
                slot: (gseq % crate::gpu::GPU_SLOTS as u64) as u32,
                gseq,
                depth,
                deep: src_depth == Depth::Sixteen,
            };
            let Some(ring) = m.gpu.clone().filter(fits) else {
                // (The last receiver went meanwhile, and the rings with it, or the GPU is
                // another.)
                return false;
            };
            (ring, at, control)
        };
        let slot = at.slot as usize;
        let Some(stamp) = control.gpu_stamp(slot) else {
            return false;
        };
        stamp.store(at.gseq * 2 + 1, Ordering::Release);
        let (to, _) = crate::gpu::slot_layout(&sizes, at.depth);
        let work = match ring.write(slot, (src, src_depth), from, (&to, at.depth)) {
            Ok(work) => work,
            Err(e) => {
                // Never read as this picture.
                stamp.store(0, Ordering::Release);
                crate::log::log(&format!("machine: a picture on the GPU: {e}"));
                return false;
            }
        };
        self.copying(GpuCopy {
            at,
            control,
            work,
            ring: Some(ring),
        })
    }

    /// Notes `copy` as on its way into the GPU ring. Not as in it when that ring went
    /// meanwhile (`false`): then it is only waited for.
    #[cfg(feature = "gpu")]
    pub(super) fn copying(&self, copy: GpuCopy) -> bool {
        let mut m = self.rings.lock_ok();
        let there = copy
            .ring
            .as_ref()
            .is_none_or(|r| m.gpu.as_ref().is_some_and(|g| Arc::ptr_eq(g, r)));
        if there {
            if m.gpu_written.len() >= 8 {
                m.gpu_written.pop_front();
            }
            m.gpu_written.push_back(copy.at);
        }
        m.gpu_pending.push_back(copy);
        there
    }

    /// The generation of the rings while there is something in them to offer.
    pub(super) fn generation(&self) -> Option<u64> {
        let m = self.rings.lock_ok();
        (m.pic.is_some() || m.sound.is_some()).then_some(m.generation)
    }

    /// The rings' offer to a receiver on this machine: (generation, the message).
    pub(super) fn offer(&self) -> Option<(u64, String)> {
        self.offer_with("")
    }

    /// [`offer`](Self::offer) with `more` attributes in the message.
    pub(super) fn offer_with(&self, more: &str) -> Option<(u64, String)> {
        let mut m = self.rings.lock_ok();
        let control = m.control()?;
        #[cfg(feature = "gpu")]
        let gpu = m.gpu.as_ref().map_or(String::new(), |g| g.offer_attrs());
        #[cfg(not(feature = "gpu"))]
        let gpu = String::new();
        Some((
            m.generation,
            crate::machine::offer_xml(
                m.generation,
                &control,
                m.pic.as_deref(),
                m.sound.as_deref(),
                &(gpu + more),
            ),
        ))
    }
}

#[cfg(feature = "gpu")]
impl LeftGpu {
    /// Waits for what was being copied into it, then lets it go.
    pub(super) fn done(self) {
        for copy in &self.copies {
            copy.work.wait(GPU_COPY_LIMIT);
        }
    }
}

#[cfg(feature = "gpu")]
impl TheirGpu {
    /// The application gave `hand`. Whether it is another than before (one whose device can't
    /// be told apart is).
    pub(super) fn give(&mut self, hand: Option<crate::gpu::GpuHandIn>) -> bool {
        let key = |h: &Option<crate::gpu::GpuHandIn>| {
            h.as_ref().map(|h| crate::gpu::device_key(&h.device))
        };
        let other = match (key(&self.hand), key(&hand)) {
            (None, None) => false,
            (Some(Some(old)), Some(Some(new))) => old != new,
            _ => true,
        };
        if other {
            self.since = Some(Instant::now());
        }
        self.hand = hand;
        other
    }

    /// The GPU that `f`'s picture is on, if it is on one: none for a frame handed to the sender
    /// before the application gave this one.
    pub(super) fn for_frame(&self, f: &MediaFrame) -> Option<crate::gpu::GpuHandIn> {
        let before = match (self.since, f.handed) {
            (Some(since), Some(handed)) => handed < since,
            _ => false,
        };
        self.hand.clone().filter(|_| !before)
    }
}

impl EncodeCache {
    /// The application has another GPU, or none: what is known of the one before is
    /// forgotten, and the rings on it go. What may have to be waited for is left to
    /// [`let_go_gpu`](Self::let_go_gpu) and given back ([`LeftGpu::done`]).
    #[cfg(feature = "gpu")]
    pub(super) fn another_gpu(&self) -> Vec<LeftGpu> {
        self.gpu.ok.store(false, Ordering::Relaxed);
        self.gpu.said.store(false, Ordering::Relaxed);
        *self.gpu.failed.lock_ok() = None;
        *self.gpu.missed.lock_ok() = None;
        self.gpu.warmed.lock_ok().clear();
        let mut left = self.small.let_go_gpu();
        left.push(self.machine.let_go_gpu());
        left
    }

    /// What was made on a GPU the application no longer gives is let go of. Waits for an
    /// encode there: not on the application's thread.
    #[cfg(feature = "gpu")]
    pub(super) fn let_go_gpu(&self) {
        {
            let mut g = self.gpu.encoder.lock_ok();
            let now = self.gpu.hand();
            let now = now.and_then(|h| crate::gpu::device_key(&h.device));
            if g.as_ref().is_some_and(|(k, _)| k.is_none() || *k != now) {
                *g = None;
                self.gpu.ok.store(false, Ordering::Relaxed);
            }
        }
        *self.gpu.narrow.lock_ok() = None;
        self.gpu.eight.clear();
        *self.scaled.shrink.lock_ok() = None;
        self.scaled.gpu.clear();
    }
}

#[cfg(feature = "gpu")]
impl GpuShq {
    /// The application's GPU, when it gave it.
    pub(super) fn hand(&self) -> Option<crate::gpu::GpuHandIn> {
        self.hand.lock_ok().hand.clone()
    }

    /// [`TheirGpu::for_frame`] of the one there is now.
    pub(super) fn hand_for(&self, f: &MediaFrame) -> Option<crate::gpu::GpuHandIn> {
        self.hand.lock_ok().for_frame(f)
    }

    /// `f`'s picture on the GPU in 8 bits a sample: as it is, or rounded there, once
    /// however many take it so. `None` where it isn't there or couldn't be.
    pub(super) fn eight(&self, f: &Arc<MediaFrame>) -> Option<crate::gpu::GpuPicture> {
        let pic = f.gpu.as_ref()?;
        match pic.desc.depth {
            Depth::Eight => Some(pic.clone()),
            Depth::Sixteen => self
                .eight
                .get_or_init(f, (), || self.narrowed(&self.hand_for(f)?, pic)),
        }
    }

    /// `pic`, of 16 bits a sample, rounded to 8 on `hand`, the application's GPU. `None` where
    /// it can't be: pictures come with their samples again for a while.
    fn narrowed(
        &self,
        hand: &crate::gpu::GpuHandIn,
        pic: &crate::gpu::GpuPicture,
    ) -> Option<crate::gpu::GpuPicture> {
        let narrow = {
            let mut n = self.narrow.lock_ok();
            let key = crate::gpu::device_key(&hand.device);
            if n.as_ref().is_none_or(|(k, _)| key.is_none() || *k != key) {
                *n = Some((key, Arc::new(crate::gpu::PlaneNarrow::new(&hand.device))));
            }
            n.as_ref().expect("made above").1.clone()
        };
        let out = narrow.run(hand, pic).ok();
        if out.is_none() {
            self.missed_now();
        }
        out
    }

    /// The GPU couldn't encode, shrink or round a picture just now.
    fn missed_now(&self) {
        *self.missed.lock_ok() = Some(Instant::now());
    }

    /// The encoder made in `g` (the `encoder` lock, held) from `hand`, if there is none of
    /// that GPU yet.
    fn make_in(&self, g: &mut Option<EncoderThere>, hand: &crate::gpu::GpuHandIn) {
        let key = crate::gpu::device_key(&hand.device);
        if g.as_ref().is_none_or(|(k, _)| *k != key) {
            *g = Some((key, self.make(hand)));
            self.ok
                .store(matches!(*g, Some((_, Ok(_)))), Ordering::Relaxed);
        }
    }

    /// Whether pictures of `fourcc` at `width` × `height` are encoded on the application's GPU:
    /// their layout, and what one of its buffers holds. (Without a GPU: by the layout.)
    pub(super) fn takes(&self, fourcc: Fourcc, width: usize, height: usize) -> bool {
        let most = self
            .hand()
            .map_or(u64::MAX, |h| crate::shq::gpu_idct::most_bytes(&h.device));
        crate::shq::gpu_encode::fits(fourcc, width, height, most)
    }

    /// `pic`, `f`'s picture at some size, encoded as SpeedHQ on the application's GPU, where
    /// the picture is (§E.27): no read-back and none of the CPU's cores; one of 16 bits a
    /// sample from all of them, at high precision (§3.9.5). `None` where it can't (the CPU
    /// encodes).
    pub(super) fn encode(
        &self,
        f: &MediaFrame,
        pic: &crate::gpu::GpuPicture,
        fourcc: Fourcc,
        width: usize,
        height: usize,
        opt: &EncodeOptions,
    ) -> Option<Vec<u8>> {
        // (One it never takes is no miss: the GPU goes on with the others.)
        if !crate::node::video::shq_on_gpu_allowed() || !self.takes(fourcc, width, height) {
            return None;
        }
        let mut g = self.encoder.lock_ok();
        // (Asked with the encoder held: one of another GPU is never given the picture.)
        let hand = self.hand_for(f)?;
        self.make_in(&mut g, &hand);
        let e = g.as_mut()?.1.as_mut().ok()?;
        if !self.said.swap(true, Ordering::Relaxed) {
            crate::log::log("SpeedHQ encoded on the GPU, from the pictures there");
        }
        let out = e.encode(pic, fourcc, width, height, opt);
        if out.is_none() {
            self.missed_now();
        }
        out
    }

    /// The encoder on the GPU, or `Err` (logged) when it can't be made there now: SpeedHQ is
    /// then encoded on the CPU, the device's other users carry on, and it is made again
    /// after a while ([`warm_size`](Self::warm_size)).
    fn make(
        &self,
        hand: &crate::gpu::GpuHandIn,
    ) -> Result<crate::shq::gpu_encode::GpuShqEncoder, ()> {
        crate::shq::gpu_encode::GpuShqEncoder::new(hand).map_err(|e| {
            let wait = self
                .failed
                .lock_ok()
                .get_or_insert_with(idn_common::backoff::Retry::of_gpu)
                .failed(Instant::now());
            let next = wait.map_or(String::new(), |w| {
                format!("; tried again in {} s", w.as_secs_f64().round())
            });
            crate::log::log(&format!(
                "SpeedHQ on the CPU: the GPU's encoder failed ({e}){next}"
            ));
        })
    }

    /// Makes the encoder ahead of the first receiver that needs it (see
    /// [`Sender::use_gpu`](super::Sender::use_gpu)), also when it couldn't be made before.
    pub(super) fn warm(&self) {
        let mut g = self.encoder.lock_ok();
        let Some(hand) = self.hand() else {
            return;
        };
        if matches!(*g, Some((_, Err(())))) {
            *g = None;
        }
        self.make_in(&mut g, &hand);
    }

    /// A blank picture of `f`'s size encoded on the GPU once, apart, the first time that
    /// size comes (the result thrown away): the encoder's buffers for it made and its
    /// shaders run before the first receiver needs them (a 2160p switcher's frame still took
    /// 62-69 ms at a receiver's join). It doesn't count as the GPU encoding yet.
    pub(super) fn warm_size(self: &Arc<Self>, f: &MediaFrame) {
        if !crate::node::video::shq_on_gpu_allowed()
            || f.planes.len() < 3
            || !matches!(f.fourcc, Fourcc::Shq0 | Fourcc::Shq2)
        {
            return;
        }
        // It couldn't be made earlier and its wait is over: made again, apart.
        let again = |r: &mut idn_common::backoff::Retry| r.due(Instant::now());
        if self.failed.lock_ok().as_mut().is_some_and(again) {
            let gpu = self.clone();
            let _ = std::thread::Builder::new()
                .name("idn-gpu-shq-warm".into())
                .spawn(move || gpu.warm());
        }
        let sizes: Vec<(u32, u32)> = f.planes.sizes()[..3]
            .iter()
            .map(|&(w, h)| (w as u32, h as u32))
            .collect();
        let key = (f.width, f.height, f.fourcc);
        {
            let mut w = self.warmed.lock_ok();
            if w.contains(&key) || w.len() >= 8 {
                return;
            }
            w.push(key);
        }
        if !self.takes(f.fourcc, f.width, f.height) {
            crate::log::log(&format!(
                "SpeedHQ on the CPU: a picture of {}x{} is too large for this GPU's buffers",
                f.width, f.height
            ));
            return;
        }
        let gpu = self.clone();
        let _ = std::thread::Builder::new()
            .name("idn-gpu-shq-warm".into())
            .spawn(move || {
                let mut g = gpu.encoder.lock_ok();
                let Some(hand) = gpu.hand() else {
                    return;
                };
                let (planes, bytes) = crate::gpu::slot_layout(&sizes, Depth::Eight);
                let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("SpeedHQ warm-up"),
                    size: bytes,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                });
                let pic = crate::gpu::GpuPicture::eight(Arc::new(buffer), planes);
                gpu.make_in(&mut g, &hand);
                if let Some((_, Ok(e))) = g.as_mut() {
                    let _ = e.encode(&pic, key.2, key.0, key.1, &EncodeOptions::default());
                }
            });
    }

    /// The GPU encodes SpeedHQ now: it was made, and hasn't missed a picture lately.
    pub(super) fn ready(&self) -> bool {
        // (Once it has encoded: made ahead, before any receiver needed it, it isn't yet.)
        self.said.load(Ordering::Relaxed) && self.made()
    }

    /// The encoder is made (ahead, or by a first picture) and hasn't missed one lately: a
    /// receiver that can't take this machine's rings is encoded there from its first
    /// picture (counted as wanting samples until the first, it made a 2160p program read
    /// back as it joined, 26-100 ms of a frame).
    pub(super) fn made(&self) -> bool {
        // (Not while the machine's processor is the CPU: pictures are read back for it.)
        crate::node::video::shq_on_gpu_allowed()
            // (A flag, not the encoder's lock: the warm-up and every encode hold that, and
            // the application asks this every frame.)
            && self.ok.load(Ordering::Relaxed)
            && self
                .missed
                .lock_ok()
                .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    }
}

impl<K: PartialEq, V: Clone, const CAP: usize> PerFrame<K, V, CAP> {
    /// The value for `f` and `key`, made by `make` the first time (outside the lock: other
    /// frames are served meanwhile, and others asking for this one wait for it).
    pub(super) fn get_or_init(&self, f: &Arc<MediaFrame>, key: K, make: impl FnOnce() -> V) -> V {
        let addr = Arc::as_ptr(f) as usize;
        let cell = {
            let mut c = self.entries.lock_ok();
            // (The newest first: that is the one asked for, nearly always.)
            let found = c.iter().rev().find(|e| {
                e.addr == addr
                    && e.key == key
                    && e.frame.upgrade().is_some_and(|x| Arc::ptr_eq(&x, f))
            });
            match found {
                Some(e) => e.value.clone(),
                None => {
                    // Those whose frame is gone first: their values (a scaled picture,
                    // tens of MB at 4K) were kept until newer ones pushed them out, also
                    // while the output was idle.
                    c.retain(|e| e.frame.strong_count() > 0);
                    if c.len() >= CAP {
                        c.pop_front();
                    }
                    let value = Arc::new(std::sync::OnceLock::new());
                    c.push_back(PerFrameEntry {
                        frame: Arc::downgrade(f),
                        addr,
                        key,
                        value: value.clone(),
                    });
                    value
                }
            }
        };
        cell.get_or_init(make).clone()
    }

    /// Lets go of them all.
    #[cfg(feature = "gpu")]
    pub(super) fn clear(&self) {
        self.entries.lock_ok().clear();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_ring_numbers_kept_are_the_setting_within_its_bounds() {
        use super::{RING_NUMBERS, ring_numbers_from};
        assert_eq!(ring_numbers_from(None), RING_NUMBERS);
        assert_eq!(ring_numbers_from(Some("not a number")), RING_NUMBERS);
        assert_eq!(ring_numbers_from(Some(" 4096 ")), 4096);
        assert_eq!(ring_numbers_from(Some("1")), 64);
        assert_eq!(ring_numbers_from(Some("10000000")), 16384);
    }
}
