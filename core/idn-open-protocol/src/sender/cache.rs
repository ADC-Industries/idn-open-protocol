//! The output's encodes, shared by its receivers: SpeedHQ (on the CPU, and on the GPU
//! where the picture is there), scaled pictures, sound, and this machine's rings (§E.26,
//! §E.27). The parts and their lock order: [`EncodeCache`].

use super::*;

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

    /// `f`'s picture on the GPU (`gpu`'s) shrunk there to `w` × `h` (its planes sized as
    /// [`scaled`](super::frames::scaled) sizes them, by whole factors), once per frame and
    /// size however many receivers take it; `None` where it can't be (another factor, no
    /// GPU): the CPU scales it, from its samples.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_for(
        &self,
        gpu: &GpuShq,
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
            let hand = gpu.hand()?;
            let shrink = {
                let mut s = self.shrink.lock_ok();
                let key = crate::gpu::device_key(&hand.device);
                if s.as_ref().is_none_or(|(k, _)| key.is_none() || *k != key) {
                    *s = Some((key, Arc::new(crate::gpu::PlaneShrink::new(&hand.device))));
                }
                s.as_ref().expect("made above").1.clone()
            };
            let out = shrink.run(&hand, pic, &sizes[..n]);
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
        enc: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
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
/// leaves it out of the rings (stale). More than the blocks that may wait for it
/// ([`FrameQueue::SOUND`]: 1500 of 32 samples at 96 kHz). Only this process's memory: not
/// part of the rings' shared layout.
const RING_NUMBERS: usize = 2048;

/// The fewest and the most `IDN_MACHINE_NUMBERS` may set (each look-up walks the table).
const RING_NUMBERS_MIN: usize = 64;
const RING_NUMBERS_MAX: usize = 16384;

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

    /// `sound`, the sound of `f` kept when a receiver's queue dropped its picture, numbered
    /// as `f` was: unnumbered, it counted as written by another receiver's thread, and was
    /// neither put in the sound ring nor sent. The rings then write it
    /// once, or find it written already.
    pub(super) fn number_like(&self, f: &Arc<MediaFrame>, sound: &Arc<MediaFrame>) {
        if !self.is_live() {
            return;
        }
        let Some(number) = self.number_of(f) else {
            return;
        };
        let mut n = self.numbers.lock_ok();
        let most = ring_numbers();
        while n.1.len() >= most {
            n.1.pop_front();
        }
        n.1.push_back((Arc::downgrade(sound), Arc::as_ptr(sound) as usize, number));
    }

    /// `f`'s number as sent; `None` if it came before the rings were wanted, or is far
    /// behind.
    fn number_of(&self, f: &Arc<MediaFrame>) -> Option<u64> {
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
    /// 16-bit planes go in beside the 8-bit ones while a receiver wants them.
    pub(super) fn picture(&self, f: &Arc<MediaFrame>) -> InRing {
        self.picture_by(f, None)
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
        let eight = if fill.is_some() {
            crate::machine::PIC_HEAD
                + f.planes.iter().map(|p| p.width * p.height).sum::<usize>()
                + f.metadata.as_deref().map_or(0, str::len)
        } else {
            crate::machine::picture_bytes(&f.planes, f.metadata.as_deref())
        };
        // (Not when they would make it larger than a slot may be.)
        let precise = f.precise.as_deref().map(Vec::as_slice).filter(|v| {
            fill.is_none()
                && m.precise_users > 0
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
        let Some(control) = m.control() else {
            return InRing::No;
        };
        #[cfg(feature = "gpu")]
        let gpu = m.gpu_written.iter().find(|e| e.0 == number).map(|e| e.1);
        #[cfg(not(feature = "gpu"))]
        let gpu = None;
        // Every reader takes it on the GPU: its samples aren't copied here at all.
        let gpu_only = gpu.is_some() && m.cpu_takers == 0 && precise.is_none();
        // No samples to write for those that read them here (a picture on the GPU only).
        if fill.is_none() && f.samples_missing() && !gpu_only {
            if new {
                // (Offered all the same: a receiver reading it is what makes the samples
                // wanted.)
                m.pic = Some(ring);
                m.generation += 1;
            }
            return InRing::No;
        }
        m.pic_seq += 1;
        let seq = m.pic_seq;
        let parts = crate::machine::Parts {
            fourcc: f.fourcc,
            width: f.width,
            height: f.height,
            frame_rate: f.frame_rate,
            timecode: f.timecode,
            timestamp: f.timestamp,
            planes: &f.planes,
            precise,
            high_precision: f.precise.is_some(),
            metadata: f.metadata.as_deref(),
            gpu,
            gpu_only,
        };
        drop(m);
        let put = match fill {
            Some(fill) => crate::machine::put_picture_filled(&ring, seq, &parts, fill),
            None => crate::machine::put_picture(&ring, seq, &parts),
        };
        let mut m = self.rings.lock_ok();
        // (The numbers began again: the last receiver went meanwhile, and the rings with
        // it. Nothing else counts pictures while this one is put in.)
        if m.pic_seq != seq {
            return InRing::No;
        }
        // A new ring is there for the receivers from its first picture on.
        if new {
            m.pic = Some(ring);
            m.generation += 1;
        }
        if !put {
            return InRing::No;
        }
        control.publish(false, seq);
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

    /// `f`'s sound in this output's sound ring (§E.26), as [`picture`](Self::picture) does.
    pub(super) fn sound(&self, f: &Arc<MediaFrame>) -> InRing {
        let Some(number) = self.number_of(f) else {
            return InRing::Stale;
        };
        let mut m = self.rings.lock_ok();
        if let Some(&(_, seq)) = m.sound_written.iter().find(|e| e.0 == number) {
            return InRing::At(seq);
        }
        if m.sound_written.back().is_some_and(|e| e.0 > number) {
            return InRing::Stale;
        }
        let need =
            crate::machine::sound_bytes(&f.audio, f.metadata.as_deref(), f.account.is_some());
        if m.sound.as_ref().is_none_or(|r| !r.fits(need)) {
            // Room for longer blocks than this one (a source's block length varies).
            let Ok(r) = crate::machine::Ring::create(
                "idn-machine-a",
                need.max(64 << 10),
                crate::machine::AUDIO_SLOTS,
            ) else {
                return InRing::No;
            };
            m.sound = Some(Arc::new(r));
            m.generation += 1;
        }
        let Some(control) = m.control() else {
            return InRing::No;
        };
        m.sound_seq += 1;
        let seq = m.sound_seq;
        let ring = m.sound.clone().expect("made above");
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
            return InRing::No;
        }
        control.publish(true, seq);
        if m.sound_written.len() >= 64 {
            m.sound_written.pop_front();
        }
        m.sound_written.push_back((number, seq));
        InRing::At(seq)
    }

    /// `f`'s picture, which the application has on its GPU (`gpu`'s) in `src` (planes
    /// `from`), copied into this output's GPU ring for receivers on this machine that take
    /// it there (§E.27), now: the application may use `src` again as soon as this returns.
    /// The ring is made while receivers on this machine may use the rings (so it is in
    /// their offer); pictures go in once one of them takes them on the GPU.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_picture(
        &self,
        gpu: &GpuShq,
        f: &Arc<MediaFrame>,
        src: &wgpu::Buffer,
        from: &[crate::gpu::PlaneAt],
    ) {
        if !self.is_live() {
            return;
        }
        let Some(number) = self.number_of(f) else {
            return;
        };
        let Some(hand) = gpu.hand() else {
            return;
        };
        let sizes: Vec<(u32, u32)> = from.iter().map(|p| (p.width, p.height)).collect();
        let (to, need) = crate::gpu::slot_layout(&sizes);
        let (ring, slot, gseq, control) = {
            let mut m = self.rings.lock_ok();
            if m.gpu_failed {
                return;
            }
            if m.gpu.as_ref().is_none_or(|r| r.slot_bytes() < need) {
                match crate::gpu::GpuRing::create(&hand, need) {
                    Ok(r) => {
                        m.gpu = Some(Arc::new(r));
                        m.generation += 1;
                    }
                    Err(e) => {
                        crate::log::log(&format!(
                            "machine: pictures on the GPU: {e}; through shared memory"
                        ));
                        m.gpu_failed = true;
                        return;
                    }
                }
            }
            if m.gpu_takers == 0 {
                return;
            }
            let Some(control) = m.control() else {
                return;
            };
            m.gpu_seq += 1;
            let gseq = m.gpu_seq;
            let slot = (gseq % crate::gpu::GPU_SLOTS as u64) as usize;
            (m.gpu.clone().expect("made above"), slot, gseq, control)
        };
        let Some(stamp) = control.gpu_stamp(slot) else {
            return;
        };
        stamp.store(gseq * 2 + 1, Ordering::Release);
        if let Err(e) = ring.write(slot, src, from, &to) {
            // Never read as this picture.
            stamp.store(0, Ordering::Release);
            crate::log::log(&format!("machine: a picture on the GPU: {e}"));
            return;
        }
        stamp.store(gseq * 2, Ordering::Release);
        let mut m = self.rings.lock_ok();
        if m.gpu_written.len() >= 8 {
            m.gpu_written.pop_front();
        }
        m.gpu_written.push_back((number, (slot as u32, gseq)));
    }

    /// The rings' offer to a receiver on this machine: (generation, the message).
    pub(super) fn offer(&self) -> Option<(u64, String)> {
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
                &gpu,
            ),
        ))
    }
}

#[cfg(feature = "gpu")]
impl GpuShq {
    /// The application's GPU, when it gave it.
    pub(super) fn hand(&self) -> Option<crate::gpu::GpuHandIn> {
        self.hand.lock_ok().clone()
    }

    /// The GPU couldn't encode or shrink a picture just now.
    fn missed_now(&self) {
        *self.missed.lock_ok() = Some(Instant::now());
    }

    /// The encoder made in `g` (the `encoder` lock, held) from `hand`, if it isn't yet.
    fn make_in(
        &self,
        g: &mut Option<Result<crate::shq::gpu_encode::GpuShqEncoder, ()>>,
        hand: &crate::gpu::GpuHandIn,
    ) {
        if g.is_none() {
            *g = Some(make_gpu_shq(hand));
            self.ok.store(matches!(*g, Some(Ok(_))), Ordering::Relaxed);
        }
    }

    /// `pic` encoded as SpeedHQ on the application's GPU, where the picture is (§E.27): no
    /// read-back and none of the CPU's cores; `None` where it can't (the CPU encodes).
    pub(super) fn encode(
        &self,
        pic: &crate::gpu::GpuPicture,
        fourcc: Fourcc,
        width: usize,
        height: usize,
        opt: &EncodeOptions,
    ) -> Option<Vec<u8>> {
        if !crate::node::video::shq_on_gpu_allowed() {
            return None;
        }
        let mut g = self.encoder.lock_ok();
        if g.is_none() {
            let hand = self.hand()?;
            self.make_in(&mut g, &hand);
        }
        let e = g.as_mut()?.as_mut().ok()?;
        if !self.said.swap(true, Ordering::Relaxed) {
            crate::log::log("SpeedHQ encoded on the GPU, from the pictures there");
        }
        let out = e.encode(pic, fourcc, width, height, opt);
        if out.is_none() {
            self.missed_now();
        }
        out
    }

    /// Makes the encoder ahead of the first receiver that needs it (see
    /// [`Sender::use_gpu`](super::Sender::use_gpu)).
    pub(super) fn warm(&self, hand: &crate::gpu::GpuHandIn) {
        let mut g = self.encoder.lock_ok();
        self.make_in(&mut g, hand);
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
        let sizes: Vec<(u32, u32)> = f.planes[..3]
            .iter()
            .map(|p| (p.width as u32, p.height as u32))
            .collect();
        let key = (f.width, f.height, f.fourcc);
        {
            let mut w = self.warmed.lock_ok();
            if w.contains(&key) || w.len() >= 8 {
                return;
            }
            w.push(key);
        }
        let gpu = self.clone();
        let _ = std::thread::Builder::new()
            .name("idn-gpu-shq-warm".into())
            .spawn(move || {
                let Some(hand) = gpu.hand() else {
                    return;
                };
                let (planes, bytes) = crate::gpu::slot_layout(&sizes);
                let pic = crate::gpu::GpuPicture {
                    buffer: Arc::new(hand.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("SpeedHQ warm-up"),
                        size: bytes,
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                        mapped_at_creation: false,
                    })),
                    planes,
                };
                let mut g = gpu.encoder.lock_ok();
                gpu.make_in(&mut g, &hand);
                if let Some(Ok(e)) = g.as_mut() {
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
            let found = c.iter().find(|e| {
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
}

/// The GPU's SpeedHQ encoder, or `Err` (logged) when this GPU can't run it: SpeedHQ is then
/// encoded on the CPU, and the device's other users carry on.
#[cfg(feature = "gpu")]
fn make_gpu_shq(hand: &crate::gpu::GpuHandIn) -> Result<crate::shq::gpu_encode::GpuShqEncoder, ()> {
    crate::shq::gpu_encode::GpuShqEncoder::new(hand).map_err(|e| {
        crate::log::log(&format!(
            "SpeedHQ on the CPU: the GPU's encoder failed ({e})"
        ));
    })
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
