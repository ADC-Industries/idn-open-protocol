//! Compressed video for receivers that take it: one encoder per codec and shape, fed
//! every picture, its packets queued for each receiver (§E.18.3, §E.18.9).

use super::*;

/// The pictures whose times an encoder's thread keeps for access units that come out
/// late (an encoder's pipeline is a picture or two deep).
const FED_KEPT: usize = 16;

/// The compressed forms of pictures kept for the encoders' threads and the receivers' (the
/// latest few); after this many pictures in a row without one, the source has gone over to
/// plain pictures and they are forgotten.
pub(super) const CODED_KEPT: usize = 8;

/// At most one "no thread for an encoder" line this often: the start is tried again on
/// every picture while threads are out.
const NO_THREAD_LOG_EVERY: Duration = Duration::from_secs(10);

impl CodecHub {
    /// The compressed form of picture `content_id`, if it came with one.
    pub(super) fn coded_for(
        &self,
        content_id: Option<u64>,
    ) -> Option<Arc<crate::codec::CodedPicture>> {
        let id = content_id?;
        let c = self.coded.lock_ok();
        c.iter().find(|(k, _)| *k == id).map(|(_, p)| p.clone())
    }

    /// The codec of the source's own compressed pictures, while it has them (a file or a
    /// gateway passing them through, R.12): receivers that decode it get them without an
    /// encode.
    pub(super) fn passing(&self) -> Option<crate::codec::Codec> {
        self.coded.lock_ok().back().map(|(_, p)| p.codec)
    }

    /// Notes whether picture `f` came with its compressed form: after [`CODED_KEPT`]
    /// without, the last ones are forgotten. Kept for good, the codec of a source long gone
    /// over to plain pictures went on being chosen for its receivers, even one this machine
    /// can't encode.
    pub(super) fn note_picture(&self, f: &MediaFrame) {
        if f.width == 0 {
            return; // sound
        }
        if self.coded_for(f.content_id).is_some() {
            self.plain.store(0, Ordering::Relaxed);
        } else if self.plain.fetch_add(1, Ordering::Relaxed) + 1 >= CODED_KEPT {
            self.coded.lock_ok().clear();
        }
    }

    /// Whether pictures on the GPU may go to the encoders at all: there is a GPU. (Not with
    /// the machine's processor set to the CPU, §N.13.)
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_there(&self) -> bool {
        crate::node::video::machine().processor != Some(crate::node::video::Processor::Cpu)
            && self.gpu.lock_ok().is_some()
    }

    /// Feeds a picture (or audio) to every running encoder.
    pub(super) fn push(&self, f: &Arc<MediaFrame>) {
        self.note_picture(f);
        // A picture only on the GPU (planes with sizes, no samples) is encoded there where
        // the encoder takes it; else it can't be here (its sound goes as the serve loop
        // sends it).
        let missing = f.samples_missing();
        #[cfg(feature = "gpu")]
        let on_gpu = missing && f.gpu.is_some() && self.gpu_there();
        for s in self.slots.lock_ok().iter() {
            #[cfg(feature = "gpu")]
            let takes = !missing || (on_gpu && s.gpu.may_try());
            #[cfg(not(feature = "gpu"))]
            let takes = !missing;
            if takes {
                s.input.push(f.clone());
            }
        }
    }

    /// Adds a receiver's queue to the encoder for `key`, starting it if needed. The
    /// receiver starts on a keyframe. With [`max_encoders`](crate::codec::CodecOutput)
    /// running, it joins one of them ([`EncKey::stands_in`]). None: none of them would do, or
    /// its thread couldn't be started.
    pub(super) fn subscribe(
        self: &Arc<Self>,
        key: EncKey,
        q: Arc<FrameQueue>,
    ) -> Option<Arc<EncSlot>> {
        let mut slots = self.slots.lock_ok();
        let slot = match slots.iter().find(|s| s.key == key) {
            Some(s) => s.clone(),
            None if slots.len() >= self.out.max_encoders.max(1) => slots
                .iter()
                .filter(|s| s.key.stands_in(&key))
                .max_by_key(|s| s.key.closeness())
                .cloned()?,
            None => {
                let s = Arc::new(EncSlot {
                    key,
                    input: Arc::default(),
                    subscribers: Mutex::default(),
                    keyframe: AtomicBool::new(true),
                    passing: AtomicBool::new(false),
                    #[cfg(feature = "gpu")]
                    gpu: GpuUse::default(),
                });
                slots.push(s.clone());
                let (hub, s2) = (self.clone(), s.clone());
                let spawned = std::thread::Builder::new().spawn(move || {
                    // A panic (an encoder, a picture of the wrong size) must not leave the
                    // slot registered with its receivers waiting for good: it goes, and
                    // their queues close, so they connect again.
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        hub.clone().encode_loop(s2.clone())
                    }));
                    if r.is_err() {
                        crate::log::log("compressed video: the encoder stopped (a panic)");
                        hub.slots.lock_ok().retain(|x| !Arc::ptr_eq(x, &s2));
                        for q in s2.subscribers.lock_ok().drain(..) {
                            q.close();
                        }
                    }
                });
                if spawned.is_err() {
                    // Out of threads: no slot left with nothing to feed its receivers
                    // (they waited for good). Tried again later.
                    static SAID: Mutex<crate::log::Throttle> =
                        Mutex::new(crate::log::Throttle::new(NO_THREAD_LOG_EVERY));
                    SAID.lock_ok()
                        .log("compressed video: no thread for an encoder", "tries");
                    slots.retain(|x| !Arc::ptr_eq(x, &s));
                    return None;
                }
                s
            }
        };
        slot.subscribers.lock_ok().push(q);
        slot.keyframe.store(true, Ordering::Relaxed);
        Some(slot)
    }

    /// The running encoders for pictures of `size` (`low`) at one picture in `every`:
    /// their codecs and numbers of receivers. Only codecs the hardware encodes: another one
    /// ran on the source's own compressed pictures, and ends with them.
    pub(super) fn running(
        &self,
        size: Option<(u32, u32)>,
        low: bool,
        every: Option<u32>,
    ) -> Vec<(crate::codec::Codec, usize)> {
        let slots = self.slots.lock_ok();
        slots
            .iter()
            .filter(|s| {
                s.key.size == size
                    && s.key.low == low
                    && s.key.every == every
                    && !s.key.only
                    && self.offered.contains(&s.key.codec)
            })
            .map(|s| (s.key.codec, s.subscribers.lock_ok().len()))
            .filter(|r| r.1 > 0)
            .collect()
    }

    pub(super) fn unsubscribe(&self, slot: &EncSlot, q: &Arc<FrameQueue>) {
        slot.subscribers.lock_ok().retain(|s| !Arc::ptr_eq(s, q));
    }

    /// Sends `f` to the slot's receivers, forgetting those that have gone. A receiver
    /// whose HX was cut for being far behind asks for a keyframe: it gets no picture
    /// after a gap to ask for one itself, and waited for the encoder's own interval (or a
    /// file's next keyframe).
    pub(super) fn deliver(slot: &EncSlot, f: Arc<MediaFrame>) {
        slot.subscribers.lock_ok().retain(|q| {
            let waiting = q.needs_key();
            let kept = q.push(f.clone()).is_some();
            if kept && !waiting && q.needs_key() {
                slot.keyframe.store(true, Ordering::Relaxed);
            }
            kept
        });
    }

    /// One encoder's thread: pictures in, access units out as HX frames (§E.18.3). Ends
    /// when no receiver uses it.
    pub(super) fn encode_loop(self: Arc<Self>, slot: Arc<EncSlot>) {
        let rx = FrameRx(slot.input.clone());
        let mut encoding = Encoding::new(self, slot);
        while encoding.has_subscribers() {
            if let Some(f) = rx.0.recv_timeout(Duration::from_millis(200)) {
                encoding.frame(f);
            }
        }
    }
}

impl EncKey {
    /// Whether what this encoder makes will do for a receiver that asked for `asked`: the same
    /// codec, no larger and no more pictures than it wants.
    pub(super) fn stands_in(&self, asked: &EncKey) -> bool {
        let fits = match (self.size, asked.size) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(b)) => a.0 <= b.0 && a.1 <= b.1,
        };
        self.codec == asked.codec
            && self.only == asked.only
            && fits
            && (self.low || !asked.low)
            && self.every.unwrap_or(1) >= asked.every.unwrap_or(1)
    }

    /// Greater the more it gives: of the ones that fit, the greatest is the nearest.
    fn closeness(&self) -> (bool, u64, std::cmp::Reverse<u32>) {
        let area = self
            .size
            .map_or(u64::MAX, |(w, h)| u64::from(w) * u64::from(h));
        (!self.low, area, std::cmp::Reverse(self.every.unwrap_or(1)))
    }
}

/// How long an encoder that couldn't take a picture from the GPU gets samples before the
/// GPU is tried again.
#[cfg(feature = "gpu")]
const GPU_MISSED_FOR: Duration = Duration::from_secs(5);

#[cfg(feature = "gpu")]
impl GpuUse {
    /// A picture on the GPU may be tried with this encoder now: it hasn't missed lately.
    pub(super) fn may_try(&self) -> bool {
        self.missed
            .lock_ok()
            .is_none_or(|t| t.elapsed() > GPU_MISSED_FOR)
    }

    /// The encoder takes its pictures from the GPU now (its receivers need no samples).
    pub(super) fn ready(&self) -> bool {
        self.took.load(Ordering::Relaxed) && self.may_try()
    }

    /// It took a picture from there.
    pub(super) fn took(&self) {
        self.took.store(true, Ordering::Relaxed);
    }

    /// It couldn't: samples again for a while.
    pub(super) fn missed(&self) {
        self.took.store(false, Ordering::Relaxed);
        *self.missed.lock_ok() = Some(Instant::now());
    }
}

/// One encoder thread's state from frame to frame (`CodecHub::encode_loop`). Each step
/// returns early once the frame has gone (or been dropped); the state it leaves is in
/// these fields only.
struct Encoding {
    hub: Arc<CodecHub>,
    slot: Arc<EncSlot>,
    /// The slot's codec's fourcc, for the HX frames it sends.
    fourcc: [u8; 4],
    /// The open encoder and the picture shape it was opened for.
    enc: Option<(Box<dyn crate::codec::VideoEncoder>, EncShape)>,
    /// The HX packets' counter (from a random start).
    counter: u64,
    /// When the last keyframe came out of the encoder.
    last_key: Instant,
    /// When a keyframe was last forced on a receiver's request (requests close together
    /// are merged).
    last_forced: Option<Instant>,
    /// When the encoder last failed to open or to encode: another try 5 s later.
    failed_at: Option<Instant>,
    /// The encoder open is the CPU's (a receiver that takes compressed video only).
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    on_cpu: bool,
    /// Passing pictures that came compressed straight through (from their keyframe on).
    passing: bool,
    /// The pictures last given to the encoder: (timecode, timestamp, metadata), for an
    /// access unit that comes out later than its picture (`Encoded::pts`).
    fed: VecDeque<(i64, i64, Option<String>)>,
    /// Pictures that came, for the key's `every` (one in N encoded).
    pictures: u64,
}

impl Encoding {
    fn new(hub: Arc<CodecHub>, slot: Arc<EncSlot>) -> Self {
        Encoding {
            fourcc: slot.key.codec.fourcc(),
            hub,
            slot,
            enc: None,
            counter: u64::from_le_bytes(crate::random::secure_random::<8>()) >> 16,
            last_key: Instant::now(),
            last_forced: None,
            failed_at: None,
            on_cpu: false,
            passing: false,
            fed: VecDeque::new(),
            pictures: 0,
        }
    }

    /// The rate of the pictures this encoder sends: the source's, divided by the key's
    /// `every`.
    fn rate(&self, f: &MediaFrame) -> (u32, u32) {
        rate_every(f.frame_rate, self.slot.key.every)
    }

    /// Whether this picture is one the key's `every` keeps: the first, then one in N.
    fn kept(&mut self) -> bool {
        let n = self.pictures;
        self.pictures += 1;
        self.slot
            .key
            .every
            .is_none_or(|every| n.is_multiple_of(u64::from(every)))
    }

    /// Whether a receiver still uses this encoder. When none does, the slot leaves the hub
    /// (under the hub's lock, so a new subscriber either finds this slot running or
    /// starts another). A receiver whose session ended is gone even if no frame came
    /// since: its queue is closed.
    fn has_subscribers(&self) -> bool {
        let mut slots = self.hub.slots.lock_ok();
        let mut subs = self.slot.subscribers.lock_ok();
        subs.retain(|q| !q.is_closed());
        if subs.is_empty() {
            drop(subs);
            slots.retain(|s| !Arc::ptr_eq(s, &self.slot));
            return false;
        }
        true
    }

    /// One frame from the output: passed on as it is, its compressed picture passed
    /// through, or its picture encoded; what comes of it goes to the receivers.
    fn frame(&mut self, f: Arc<MediaFrame>) {
        // Audio on its own, pre-encoded frames, and pictures with alpha (which
        // compressed video can't carry) pass through as they are.
        let alpha = matches!(f.fourcc, Fourcc::Shq7 | Fourcc::Shq9);
        // (A picture sent compressed only, without its planes, goes on: passed
        // through, or dropped below if it would have to be encoded.)
        let coded_only = f.planes.is_empty() && self.hub.coded_for(f.content_id).is_some();
        // One picture in N (§E.16.2): the others never reach the encoder, which runs at
        // the lower rate; their sound goes on.
        let picture = (!f.planes.is_empty() || coded_only) && f.hx_video.is_none();
        if picture && !self.kept() {
            if let Some(a) = audio_part(&f) {
                CodecHub::deliver(&self.slot, a);
            }
            return;
        }
        if (f.planes.is_empty() && !coded_only) || f.hx_video.is_some() || alpha {
            if alpha {
                self.slot.keyframe.store(true, Ordering::Relaxed);
            }
            CodecHub::deliver(&self.slot, f);
            return;
        }
        let wants = Wants {
            video: true,
            size: self.slot.key.size,
            low: self.slot.key.low,
            ..Default::default()
        };
        let size = target_size(&f, &wants);
        // Already compressed in this codec at this size and rate: as it is, no encode
        // (R.12).
        let coded = self.hub.coded_for(f.content_id).filter(|c| {
            c.codec == self.slot.key.codec
                && size == (f.width, f.height)
                && self.slot.key.every.is_none()
        });
        if self.pass_through(&f, coded, size) {
            return;
        }
        // Compressed only and not passing: nothing to encode it from (its sound
        // goes on). The output says it needs pictures meanwhile.
        if f.planes.is_empty() {
            if let Some(a) = audio_part(&f) {
                CodecHub::deliver(&self.slot, a);
            }
            return;
        }
        self.ensure_encoder(&f, size);
        if let Some(out) = self.encode(&f, size) {
            self.deliver_packets(&f, size, out);
        }
    }

    /// The source's own compressed picture (`coded`: in this codec, at this size) sent as
    /// it came, from its keyframe on (R.12). Gives whether the frame went so; if not, it
    /// is to be encoded (and passing stopped, if it was on).
    fn pass_through(
        &mut self,
        f: &MediaFrame,
        coded: Option<Arc<crate::codec::CodedPicture>>,
        (w, h): (usize, usize),
    ) -> bool {
        // A receiver asked for a keyframe (a new one) while the source's own pictures
        // pass through mid-GOP: encoded from this picture's planes until the source's
        // next keyframe (which the pass-through takes up again, cleanly), rather than
        // the receiver waiting a GOP of several seconds.
        if self.passing
            && !f.planes.is_empty()
            && self.slot.keyframe.load(Ordering::Relaxed)
            && coded.as_ref().is_some_and(|c| !c.keyframe)
        {
            self.passing = false;
            self.slot.passing.store(false, Ordering::Relaxed);
            self.last_forced = None;
        }
        let c = match coded {
            Some(c) if self.passing || c.keyframe => c,
            Some(_) => return false, // encode until the next compressed keyframe
            None => {
                if self.passing {
                    // Back to encoding: start the encoder's stream on a keyframe.
                    self.passing = false;
                    self.slot.passing.store(false, Ordering::Relaxed);
                    self.slot.keyframe.store(true, Ordering::Relaxed);
                    self.last_forced = None;
                }
                return false;
            }
        };
        self.passing = true;
        self.slot.passing.store(true, Ordering::Relaxed);
        // The source's keyframe answers any receiver waiting for one.
        if c.keyframe {
            self.slot.keyframe.store(false, Ordering::Relaxed);
        }
        let packet = crate::hx::CompressedPacket {
            fourcc: self.fourcc,
            pts: f.timecode,
            dts: f.timecode,
            counter: self.counter,
            flags: u32::from(c.keyframe) * crate::hx::FLAG_KEYFRAME,
            data: &if c.keyframe && c.codec != crate::codec::Codec::Av1 {
                crate::hx::with_parameter_sets(
                    &c.data,
                    &c.extra,
                    c.codec == crate::codec::Codec::Hevc,
                )
            } else {
                c.data.clone()
            },
            extra: if c.keyframe { &c.extra } else { &[] },
        }
        .encode();
        self.counter += 1;
        self.hub.passed.fetch_add(1, Ordering::Relaxed);
        CodecHub::deliver(
            &self.slot,
            Arc::new(MediaFrame {
                fourcc: f.fourcc,
                width: w,
                height: h,
                frame_rate: f.frame_rate,
                audio: f.audio.clone(),
                sample_rate: f.sample_rate,
                timecode: f.timecode,
                timestamp: f.timestamp,
                metadata: f.metadata.clone(),
                account: f.account,
                hx_video: Some((self.fourcc, c.keyframe, packet)),
                ..Default::default()
            }),
        );
        true
    }

    /// Opens an encoder for `f`'s shape when none is open for it, unless the last try
    /// failed less than 5 s ago: the hardware's where it has the codec; for receivers
    /// that take compressed video only, else (or when the hardware's fails) the CPU's
    /// (§E.18.1). A new encoder starts on a keyframe; one that fails to open leaves none.
    fn ensure_encoder(&mut self, f: &MediaFrame, (w, h): (usize, usize)) {
        let rate = self.rate(f);
        let shape = (w, h, rate);
        let due = self.enc.as_ref().is_none_or(|(_, sh)| *sh != shape)
            && self
                .failed_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        if !due {
            return;
        }
        let fps = rate.0 as f64 / rate.1.max(1) as f64;
        let cfg = crate::codec::EncoderConfig {
            codec: self.slot.key.codec,
            width: w,
            height: h,
            frame_rate: rate,
            bitrate: self.hub.out.bitrate(w, h),
            keyframe_interval: (fps * crate::codec::KEYFRAME_INTERVAL.as_secs_f64())
                .round()
                .max(1.0) as u32,
        };
        let k = &self.slot.key;
        let mut on = false;
        let mut opened = if self.hub.offered.contains(&k.codec) {
            self.hub.out.encoder.open(&cfg)
        } else {
            Err(std::io::Error::other("no hardware encoder for it"))
        };
        if opened.is_err() && k.only && self.hub.cpu.contains(&k.codec) {
            opened = self.hub.out.encoder.open_cpu(&cfg);
            on = opened.is_ok();
        }
        self.on_cpu = on;
        match opened {
            Ok(e) => {
                self.enc = Some((e, shape));
                self.failed_at = None;
                self.slot.keyframe.store(true, Ordering::Relaxed);
            }
            Err(e) => {
                crate::log::log(&format!(
                    "{} encoder for {w}x{h} failed to open: {e}; sending SpeedHQ",
                    self.slot.key.codec.name()
                ));
                self.enc = None;
                self.failed_at = Some(Instant::now());
            }
        }
    }

    /// `f`'s picture through the encoder, a keyframe forced every KEYFRAME_INTERVAL and
    /// on request (merged, §E.18.3): from the GPU where the picture is there and the
    /// encoder takes it (scaled there too), from its samples otherwise. `None` when
    /// nothing is to be sent from the encoder: with no encoder, or when it fails (closed,
    /// another try in 5 s), the frame went on as it is (SpeedHQ rather than nothing); a
    /// picture only on the GPU that the encoder couldn't take is dropped (the next come
    /// with their samples).
    fn encode(
        &mut self,
        f: &Arc<MediaFrame>,
        (w, h): (usize, usize),
    ) -> Option<Vec<crate::codec::Encoded>> {
        let Some((e, _)) = self.enc.as_mut() else {
            CodecHub::deliver(&self.slot, f.clone());
            return None;
        };
        let asked = self.slot.keyframe.load(Ordering::Relaxed)
            && self
                .last_forced
                .is_none_or(|t| t.elapsed() >= crate::codec::KEYFRAME_MERGE);
        let force = asked || self.last_key.elapsed() >= crate::codec::KEYFRAME_INTERVAL;
        if asked {
            self.slot.keyframe.store(false, Ordering::Relaxed);
            self.last_forced = Some(Instant::now());
        }
        // (The device taken out first: a lock held in the match's scrutinee lasts the
        // whole match, and `gpu_there` takes it again.)
        #[cfg(feature = "gpu")]
        let hand = self.hub.gpu.lock_ok().clone();
        #[cfg(feature = "gpu")]
        let from_gpu = match (f.gpu.as_ref(), hand) {
            // A CPU encoder takes samples: it keeps them coming, for itself (the output's
            // hardware encoders go on taking theirs from the GPU).
            _ if self.on_cpu => {
                self.slot.gpu.missed();
                None
            }
            (Some(g), Some(hand)) if self.hub.gpu_there() && self.slot.gpu.may_try() => {
                let r = e.encode_gpu(g, &hand, f.timecode, force);
                match &r {
                    Some(Ok(_)) => self.slot.gpu.took(),
                    _ => self.slot.gpu.missed(),
                }
                r
            }
            _ => None,
        };
        #[cfg(not(feature = "gpu"))]
        let from_gpu: Option<std::io::Result<Vec<crate::codec::Encoded>>> = None;
        let result = match from_gpu {
            Some(r) => r,
            None if f.samples_missing() => return None,
            None => {
                let planes = if (w, h) != (f.width, f.height) {
                    self.hub
                        .scaled
                        .get_or_init(f, (w, h), || Arc::new(scaled(f, w, h)))
                } else {
                    f.planes.clone()
                };
                e.encode(&planes, f.fourcc, f.timecode, force)
            }
        };
        match result {
            Ok(out) => Some(out),
            Err(err) => {
                // As when it won't open: SpeedHQ, this frame on, and another try in
                // 5 s (reopened at once, an encoder that opens but fails every frame
                // was reopened every frame, and its receivers had no picture).
                crate::log::log(&format!(
                    "{} encoder failed: {err}; sending SpeedHQ, trying again in 5 s",
                    self.slot.key.codec.name()
                ));
                self.enc = None;
                self.failed_at = Some(Instant::now());
                CodecHub::deliver(&self.slot, f.clone());
                None
            }
        }
    }

    /// The access units the encoder gave for `f`, as HX frames to the receivers, each
    /// with the time and metadata of the picture it is of. `f`'s sound goes with its own
    /// picture, else on its own (nothing out: an encoder starting).
    fn deliver_packets(
        &mut self,
        f: &MediaFrame,
        (w, h): (usize, usize),
        out: Vec<crate::codec::Encoded>,
    ) {
        if self.fed.len() >= FED_KEPT {
            self.fed.pop_front();
        }
        self.fed
            .push_back((f.timecode, f.timestamp, f.metadata.clone()));
        let mut audio = Some(f.audio.clone());
        let rate = self.rate(f);
        self.hub
            .encoded
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        let codec = self.slot.key.codec;
        for p in out {
            if p.keyframe {
                self.last_key = Instant::now();
            }
            // The picture this is of: by its pts (an encoder with delay), else the one
            // just given. The given frame's sound goes with its own picture, else on
            // its own below.
            let (timecode, timestamp, metadata) = p
                .pts
                .and_then(|pts| self.fed.iter().rev().find(|e| e.0 == pts))
                .map_or_else(
                    || (f.timecode, f.timestamp, f.metadata.clone()),
                    |e| (e.0, e.1, e.2.clone()),
                );
            let sound = if timecode == f.timecode {
                audio.take().unwrap_or_default()
            } else {
                Vec::new()
            };
            let hevc = codec == crate::codec::Codec::Hevc;
            let data = if p.keyframe && codec != crate::codec::Codec::Av1 {
                crate::hx::with_parameter_sets(&p.data, &p.extra, hevc)
            } else {
                p.data
            };
            let packet = crate::hx::CompressedPacket {
                fourcc: self.fourcc,
                pts: timecode,
                dts: timecode,
                counter: self.counter,
                flags: u32::from(p.keyframe) * crate::hx::FLAG_KEYFRAME,
                data: &data,
                extra: if p.keyframe { &p.extra } else { &[] },
            }
            .encode();
            self.counter += 1;
            CodecHub::deliver(
                &self.slot,
                Arc::new(MediaFrame {
                    fourcc: f.fourcc,
                    width: w,
                    height: h,
                    frame_rate: rate,
                    // (The sound's: none when it goes on its own.)
                    account: f.account.filter(|_| !sound.is_empty()),
                    audio: sound,
                    sample_rate: f.sample_rate,
                    timecode,
                    timestamp,
                    metadata,
                    hx_video: Some((self.fourcc, p.keyframe, packet)),
                    ..Default::default()
                }),
            );
        }
        if let Some(a) = audio.filter(|a| !a.is_empty()) {
            CodecHub::deliver(
                &self.slot,
                Arc::new(MediaFrame {
                    fourcc: f.fourcc,
                    frame_rate: f.frame_rate,
                    audio: a,
                    sample_rate: f.sample_rate,
                    timecode: f.timecode,
                    timestamp: f.timestamp,
                    account: f.account,
                    ..Default::default()
                }),
            );
        }
    }
}

/// A picture rate (numerator, denominator) with one picture in `every` kept, in lowest
/// terms (60/1 in 2 is 30/1, 30000/1001 in 2 is 15000/1001).
pub(super) fn rate_every((num, den): (u32, u32), every: Option<u32>) -> (u32, u32) {
    let Some(n) = every.filter(|&n| n > 1) else {
        return (num, den);
    };
    let den = u64::from(den.max(1)) * u64::from(n);
    let num = u64::from(num);
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let g = a.max(1);
    let (num, den) = (num / g, den / g);
    // (A denominator past u32 only for rates no source has: kept as close as fits.)
    match u32::try_from(den) {
        Ok(d) => (num as u32, d),
        Err(_) => ((num * u64::from(u32::MAX) / den) as u32, u32::MAX),
    }
}
