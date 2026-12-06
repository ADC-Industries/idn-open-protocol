//! A group: one encode (video and audio) and the destinations it feeds.

use super::*;

impl Group {
    /// Sound is to be waited for at a file's start: the source has some, or it is too soon
    /// to tell (it comes a little after the pictures). A source without sound starts on
    /// its pictures at once, not three keyframes later.
    pub(super) fn expects_sound(&self) -> bool {
        self.heard_sound.load(Ordering::Relaxed) || self.started.elapsed() < Duration::from_secs(2)
    }
}

impl Group {
    pub(super) fn push(&self, f: TappedFrame) {
        let mut q = self.input.lock_ok();
        if !f.planes.is_empty()
            && q.iter().filter(|x| !x.planes.is_empty()).count() >= MAX_WAITING_PICTURES
        {
            // Keep the oldest picture's audio, drop its picture.
            if let Some(old) = q.iter_mut().find(|x| !x.planes.is_empty()) {
                old.planes = Arc::default();
                old.width = 0;
                self.skipped.fetch_add(1, Ordering::Relaxed);
                *self.last_skip.lock_ok() = Some(Instant::now());
            }
        }
        if q.len() >= MAX_WAITING {
            q.pop_front();
        }
        q.push_back(f);
        self.ready.notify_one();
    }

    pub(super) fn distribute(&self, p: Pkt) {
        let p = Arc::new(p);
        let mut overflowed = false;
        for d in self.dests.lock_ok().iter() {
            overflowed |= d.offer(p.clone());
        }
        if overflowed {
            self.keyframe.store(true, Ordering::Relaxed);
        }
    }

    /// Encodes until the gateway goes or no destination is left.
    pub(super) fn encode_loop(self: Arc<Self>, ff: Arc<Ffmpeg>) {
        // However this thread ends, a panic included, the group has ended: a destination
        // added later starts a new one (lab 348-A: later recordings joined a group whose
        // thread had died, and were empty).
        struct Ended<'a>(&'a AtomicBool);
        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _ended = Ended(&self.stop);
        let mut st = EncodeState::new(self.settings.audio_tracks.clamp(1, 8) as usize);
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let Some(live) = self.live_dests(&mut st.idle_since) else {
                return;
            };
            let Some(mut f) = self.next_frame() else {
                continue;
            };
            let audio_shift = self.to_48k(&mut st, &mut f);
            if !live {
                self.keyframe.store(true, Ordering::Relaxed);
                continue;
            }
            let t0 = *st.t0.get_or_insert(f.timestamp);
            // A second's grace before silence stands in: the sound may come apart from
            // the pictures, and a little after them.
            let heard = *st.last_audio.get_or_insert_with(Instant::now);
            let rate = self.sound_rate(&mut st, &f);
            self.open_sound_early(&mut st, &f, rate);
            if !self.encode_audio(&mut st, &f, audio_shift, t0, heard, rate) {
                continue;
            }
            if f.planes.is_empty() {
                continue;
            }
            // Sizes without samples and no picture on the GPU to draw from: nothing to
            // encode (lab 348-A: such pictures reached the encoder after a recording
            // stopped, and it panicked).
            #[cfg(feature = "gpu")]
            let on_gpu = f.gpu.is_some();
            #[cfg(not(feature = "gpu"))]
            let on_gpu = false;
            if !on_gpu && f.planes[0].data.is_empty() {
                continue;
            }
            // Video: the GPU, at the wanted size.
            let (w, h) = fit(f.width, f.height, self.settings.size);
            if !self.open_video(&ff, &mut st, &f, (w, h)) {
                continue;
            }
            self.encode_picture(&mut st, f, (w, h), t0, ff.cpu_fallback());
        }
    }

    /// Whether any destination is still live; `None` when the group has ended.
    ///
    /// Ends a while after the last destination was removed (decided under the `dests`
    /// lock, where destinations join: none can join a group that ended). Every
    /// destination ended (a recording failed, its disk full) but not removed: nothing
    /// encoded for it (the encoder ran on for nobody, deep bug run 2026-11-09); one added
    /// later starts on a keyframe.
    fn live_dests(&self, idle_since: &mut Option<Instant>) -> Option<bool> {
        let ds = self.dests.lock_ok();
        let live = ds.iter().any(|d| !d.ended());
        if ds.is_empty() {
            let t = *idle_since.get_or_insert_with(Instant::now);
            if t.elapsed() > Duration::from_secs(5) {
                self.stop.store(true, Ordering::Relaxed);
                return None;
            }
        } else {
            *idle_since = None;
        }
        Some(live)
    }

    /// The next frame waiting, after up to 200 ms for one when none is.
    fn next_frame(&self) -> Option<TappedFrame> {
        let mut q = self.input.lock_ok();
        if q.is_empty() {
            // A poisoned lock waits on (consistency round 2026-12-02).
            q = idn_common::sync::CondvarOk::wait_timeout_ok(
                &self.ready,
                q,
                Duration::from_millis(200),
            )
            .0;
        }
        q.pop_front()
    }

    /// A group with streams sends 48 kHz (with recordings only while the sound is at
    /// 48 kHz, K7-1): `f`'s sound converted when it comes at another rate. Returns the
    /// sound's own time against the frame's, 100 ns (K7-3).
    fn to_48k(&self, st: &mut EncodeState, f: &mut TappedFrame) -> i64 {
        let mut audio_shift: i64 = 0;
        if self.streams.load(Ordering::Relaxed) && f.sample_rate != 48_000 && f.sample_rate > 0 {
            if !f.audio.is_empty() {
                let ch = f.audio.len();
                if st
                    .to_48k
                    .as_ref()
                    .is_none_or(|(r, c, _)| *r != f.sample_rate || *c != ch)
                {
                    st.to_48k = idn_open_protocol::audio::resample::Rate::new(
                        f.sample_rate,
                        48_000,
                        ch,
                        480,
                        0.0,
                    )
                    .ok()
                    .map(|r| (f.sample_rate, ch, r));
                }
                if let Some((_, _, conv)) = st.to_48k.as_mut() {
                    let len = f.audio.first().map_or(0, Vec::len) as i64;
                    conv.push(&f.audio);
                    let mut out = vec![Vec::new(); ch];
                    let _ = conv.pull(|o, n| {
                        for (d, s) in out.iter_mut().zip(o) {
                            d.extend_from_slice(&s[..n]);
                        }
                    });
                    // The block out starts where its sound was taken: before the
                    // input's end by what the converter holds and its filter's delay
                    // (bug run K7-3: stamped as the input, 0–480 frames read as drift,
                    // eased, and the sound settled ~5 ms late).
                    let n = out.first().map_or(0, Vec::len) as i64;
                    let r_in = i64::from(f.sample_rate);
                    audio_shift = (len - conv.pending() as i64) * 10_000_000 / r_in
                        - (conv.output_delay() as i64 + n) * 10_000_000 / 48_000;
                    f.audio = out;
                }
            }
            f.sample_rate = 48_000;
        }
        audio_shift
    }

    /// The rate the sound comes at: a picture's own (48 kHz when it has no sound) says
    /// nothing, so pictures and silence keep the sound's (bug run K7-2: the first picture
    /// opened AAC at 48 kHz and the first sound reopened both encoders; a silence split a
    /// 96 kHz recording at 48 and back).
    fn sound_rate(&self, st: &mut EncodeState, f: &TappedFrame) -> u32 {
        if !f.audio.is_empty() && f.sample_rate >= 8000 {
            st.sound_rate = Some(f.sample_rate);
        }
        st.sound_rate.unwrap_or_else(|| {
            if self.streams.load(Ordering::Relaxed) {
                48_000
            } else {
                // Not the machine's: an input's recording comes at the input's rate,
                // mostly 48 kHz (bug run L4-1: opened at the machine's 96, both
                // encoders reopened at the first sound); a program's gateway is told.
                match self.rate.load(Ordering::Relaxed) {
                    0 => 48_000,
                    hz => hz,
                }
            }
        })
    }

    /// The AAC encoders for every track at `rate`: the later tracks' opened first.
    fn open_aac(&self, tracks: usize, rate: u32) -> io::Result<(AacEncoder, Vec<AacEncoder>)> {
        let more: io::Result<Vec<AacEncoder>> = (1..tracks)
            .map(|_| AacEncoder::open(rate, self.settings.audio_kbps, true))
            .collect();
        AacEncoder::open(rate, self.settings.audio_kbps, true).and_then(|a| Ok((a, more?)))
    }

    /// Pictures and no sound yet: the AAC encoder opens now (at the sound's rate as far
    /// as it is known), so the pictures can start the file; waiting for the sound or the
    /// silence a second later, a source without sound lost its first second. Sound at
    /// another rate opens it again.
    fn open_sound_early(&self, st: &mut EncodeState, f: &TappedFrame, rate: u32) {
        if st.aenc.is_none()
            && !f.planes.is_empty()
            && let Ok((a, more)) = self.open_aac(st.tracks, rate)
        {
            st.aenc = Some(a);
            st.extra = more;
        }
    }

    /// Audio: AAC, lined up with the video by timestamp; silence when the output has
    /// sent no sound for a second, so platforms get audio. `false` when the frame goes
    /// no further (the AAC encoder failed to open).
    fn encode_audio(
        &self,
        st: &mut EncodeState,
        f: &TappedFrame,
        audio_shift: i64,
        t0: i64,
        heard: Instant,
        rate: u32,
    ) -> bool {
        let due = !f.audio.is_empty()
            || (!f.planes.is_empty() && heard.elapsed() > Duration::from_secs(1));
        if !due {
            return true;
        }
        if st.aenc.as_ref().is_none_or(|a| a.rate != rate) {
            match self.open_aac(st.tracks, rate) {
                Ok((a, more)) => {
                    st.aenc = Some(a);
                    st.extra = more;
                    st.venc = None; // new parameters: reopen both, then the muxers
                }
                Err(e) => {
                    log(&format!("gateway: AAC encoder failed: {e}"));
                    return false;
                }
            }
        }
        let pts = (f.timestamp + audio_shift - t0).max(0) * rate as i64 / 10_000_000;
        // No sound from the output for a second: silence, so platforms get audio.
        let silence;
        let mut eased: Vec<Vec<f32>> = Vec::new();
        let channels: Vec<&[f32]> = if f.audio.is_empty() {
            let a = st.aenc.as_mut().unwrap();
            a.sync_to(pts, rate as i64 / 10);
            for e in &mut st.extra {
                e.sync_to(pts, rate as i64 / 10);
            }
            let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
            silence = vec![0f32; silence_len(rate, fps, a.drift(pts))];
            // The 48 kHz conversion started again with the sound (bug run M7-5: what
            // it held came out ahead of the sound's new start).
            st.to_48k = None;
            st.realign = true;
            vec![&silence, &silence]
        } else {
            st.last_audio = Some(Instant::now());
            self.heard_sound.store(true, Ordering::Relaxed);
            let (realigned, skip) = st.line_up_sound(pts, rate);
            // Easing: each block a thousandth longer or shorter (1.7 cents; at 1%,
            // 17 cents was heard on held notes): 1 ms a second.
            if st.easing != 0
                && !realigned
                && let Some(n) = f.audio.first().map(Vec::len).filter(|&n| n >= 100)
            {
                let m = (n as i64 + st.easing * (n as i64 / 1000).max(1)) as usize;
                eased = f.audio.iter().map(|ch| stretch(ch, m)).collect();
            }
            // Each later track: aligned or kept in step exactly as the first.
            for e in &mut st.extra {
                if realigned {
                    e.align(pts);
                } else {
                    e.sync_to(pts, rate as i64 / 10);
                }
            }
            if eased.is_empty() {
                f.audio.iter().map(|c| &c[skip.min(c.len())..]).collect()
            } else {
                eased.iter().map(Vec::as_slice).collect()
            }
        };
        self.push_sound(st, &channels);
        true
    }

    /// One block of sound into every track's encoder (the later tracks first) and its
    /// packets out to the destinations.
    fn push_sound(&self, st: &mut EncodeState, channels: &[&[f32]]) {
        // The later tracks' channels: 3–4, 5–6, … (one alone: mono; none: silence).
        let n = channels.first().map_or(0, |c| c.len());
        let quiet = vec![0f32; n];
        for (k, e) in st.extra.iter_mut().enumerate() {
            let (l, r) = (channels.get(2 * k + 2), channels.get(2 * k + 3));
            let pair: [&[f32]; 2] = match (l, r) {
                (Some(l), Some(r)) => [l, r],
                (Some(l), None) => [l, l],
                _ => [&quiet, &quiet],
            };
            match e.push(&pair) {
                Ok(pkts) => {
                    for (data, pts) in pkts {
                        self.distribute(Pkt {
                            made: Instant::now(),
                            video: false,
                            track: k + 1,
                            data,
                            pts,
                            key: true,
                        });
                    }
                }
                Err(e) => log(&format!("gateway: AAC track {}: {e}", k + 2)),
            }
        }
        match st.aenc.as_mut().unwrap().push(channels) {
            Ok(pkts) => {
                for (data, pts) in pkts {
                    self.distribute(Pkt {
                        made: Instant::now(),
                        video: false,
                        track: 0,
                        data,
                        pts,
                        key: true,
                    });
                }
            }
            Err(e) => log(&format!("gateway: AAC: {e}")),
        }
    }

    /// The video encoder (re)opened when there is none, the size changed or only the bit
    /// rate did. `false` when this frame goes no further.
    fn open_video(
        &self,
        ff: &Ffmpeg,
        st: &mut EncodeState,
        f: &TappedFrame,
        (w, h): (usize, usize),
    ) -> bool {
        let wanted = self.bitrate.load(Ordering::Relaxed);
        // A 10-bit encoder takes only 16-bit planes: a picture without them (the source
        // stopped sending them) opens an 8-bit one, or every picture from here on was
        // dropped.
        if st.venc_hdr && st.venc.is_some() && f.precise.is_none() {
            log("gateway: pictures without 16-bit planes: the encoder opened again in 8 bits");
            st.venc = None;
        }
        // Only the bit rate changed (an adaptive stream): a new encoder, the same stream.
        let rate_only = st
            .venc
            .as_ref()
            .is_some_and(|v| v.1 == (w, h) && v.2 != wanted);
        if !(st.venc.as_ref().is_none_or(|v| v.1 != (w, h)) || rate_only) {
            return true;
        }
        let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
        let cfg = EncoderConfig {
            codec: self.settings.codec,
            width: w,
            height: h,
            frame_rate: f.frame_rate,
            bitrate: wanted,
            keyframe_interval: (fps * self.settings.keyframe_interval.as_secs_f64())
                .round()
                .max(1.0) as u32,
        };
        // An HDR output's pictures (16-bit beside the 8-bit): 10 bits, BT.2100.
        let hdr = (*self.hdr.lock_ok())
            .filter(|_| f.precise.is_some() && !self.sdr_only && !st.hdr_failed);
        // Pictures on the application's GPU: an encoder on that device where
        // there is one (Windows: Direct3D 12), else the usual one (§E.27).
        #[cfg(feature = "gpu")]
        let on_gpu = f
            .gpu
            .as_ref()
            .filter(|_| hdr.is_none() && st.on_cpu != Some(true))
            .and_then(|_| self.gpu.lock_ok().as_ref().and_then(|g| g()))
            .and_then(|hand| crate::open_encoder_for_files_on_gpu(&cfg, &hand));
        #[cfg(not(feature = "gpu"))]
        let on_gpu = None;
        // Once on the CPU, kept there; a new rate for a GPU encoder only on the GPU (the
        // destinations keep their header).
        let side = match (st.on_cpu, rate_only) {
            (Some(true), _) => crate::Side::Cpu,
            (_, true) => crate::Side::Gpu,
            _ => crate::Side::Any,
        };
        let mut cpu = st.on_cpu == Some(true);
        let opened = match (on_gpu, hdr) {
            (_, Some(t)) => crate::open_encoder_for_files_hdr(ff, &cfg, t),
            (Some(e), None) => {
                cpu = false;
                Ok(e)
            }
            (None, None) => crate::open_encoder_for_files_on(ff, &cfg, side).map(|(e, c)| {
                cpu = c;
                e
            }),
        };
        let opened_hdr = hdr.is_some();
        if opened.is_ok() {
            if !opened_hdr {
                st.on_cpu = Some(cpu);
            }
            if st.open_failures > 0 {
                st.open_failures = 0;
                for d in self.dests.lock_ok().iter() {
                    d.encoder_trouble(None);
                }
            }
        }
        match opened {
            Ok(e) if rate_only => {
                // Not every GPU encoder takes a new rate as it runs; a new one
                // does, on all. Its parameter sets may differ (the rate is in
                // them): they go in band, in front of its first keyframe.
                let old = self.params.lock_ok().as_ref().map(|s| s.video.extradata());
                let new = e.parameters().map(|p| p.extradata()).unwrap_or_default();
                st.headers = (old.as_deref() != Some(&new[..]) && annex_b(&new)).then_some(new);
                st.venc = Some((e.encoder, (w, h), wanted));
                st.venc_hdr = opened_hdr;
                self.keyframe.store(true, Ordering::Relaxed);
                st.pending_pts.clear();
            }
            Err(e) if rate_only => {
                log(&format!("gateway: a new bit rate: {e}"));
                let v = st.venc.as_mut().unwrap();
                v.2 = wanted; // not tried again until the rate changes again
            }
            Ok(e) => {
                let (Some(a), Ok(vp)) = (st.aenc.as_ref(), e.parameters()) else {
                    return false;
                };
                let Ok(ap) = a.parameters() else { return false };
                let Ok(extra_audio) = st
                    .extra
                    .iter()
                    .map(|e| e.parameters())
                    .collect::<io::Result<Vec<_>>>()
                else {
                    return false;
                };
                st.version += 1;
                *self.params.lock_ok() = Some(Arc::new(Streams {
                    video: vp,
                    audio: ap,
                    extra_audio,
                    audio_rate: a.rate,
                    version: st.version,
                }));
                st.venc = Some((e.encoder, (w, h), wanted));
                st.venc_hdr = opened_hdr;
                st.headers = None;
                self.keyframe.store(true, Ordering::Relaxed);
                st.pending_pts.clear();
            }
            Err(e) if opened_hdr => {
                log(&format!(
                    "gateway: no 10-bit encoder for the HDR program ({e}): {} in 8 bits, SDR",
                    self.settings.codec.name()
                ));
                st.hdr_failed = true;
                return false;
            }
            Err(e) => {
                log(&format!(
                    "gateway: {} encoder failed: {e}",
                    self.settings.codec.name()
                ));
                st.open_failures += 1;
                if st.open_failures >= 3 {
                    let why = e.to_string();
                    for d in self.dests.lock_ok().iter() {
                        d.encoder_trouble(Some(&why));
                    }
                }
                std::thread::sleep(Duration::from_secs(1));
                return false;
            }
        }
        true
    }

    /// One picture into the open video encoder: its pts (90 kHz, rising), a keyframe
    /// when one is asked for, its closed captions, then the 10-bit or the 8-bit path.
    fn encode_picture(
        &self,
        st: &mut EncodeState,
        f: TappedFrame,
        (w, h): (usize, usize),
        t0: i64,
        ff_cpu_fallback: bool,
    ) {
        let mut pts = (f.timestamp - t0).max(0) * 9 / 1000;
        if pts <= st.last_vpts {
            pts = st.last_vpts + 1;
        }
        st.last_vpts = pts;
        st.pending_pts.push_back(pts);
        let force = self.keyframe.swap(false, Ordering::Relaxed);
        let (e, _, _) = st.venc.as_mut().unwrap();
        // Closed captions with the picture, into the video (switcher §S.29).
        e.captions_next(&f.captions);
        if st.venc_hdr {
            self.encode_hdr(st, &f, pts, force, (w, h));
            return;
        }
        self.encode_sdr(st, f, pts, force, (w, h), ff_cpu_fallback);
    }

    /// 10 bits (R.24): the picture's 16-bit planes, scaled to the encoder's size when the
    /// output has a size of its own. Three errors in a row and the output goes on in 8
    /// bits; before that the encoder opens again.
    fn encode_hdr(
        &self,
        st: &mut EncodeState,
        f: &TappedFrame,
        pts: i64,
        force: bool,
        (w, h): (usize, usize),
    ) {
        let (e, _, _) = st.venc.as_mut().unwrap();
        let r = match &f.precise {
            Some(p) if (f.width, f.height) == (w, h) => e.encode16(p, pts, force),
            Some(p) => {
                match crate::encode::scale_p216(p, (w, h), &mut st.scaler16, &mut st.scaled16) {
                    Ok(sp) => e.encode16(&sp, pts, force),
                    Err(err) => {
                        log(&format!("gateway: scaling a 16-bit picture: {err}"));
                        self.drop_picture(&mut st.pending_pts, force);
                        return;
                    }
                }
            }
            // (`open_video` opens an 8-bit encoder for such a picture: not reached.)
            None => {
                self.drop_picture(&mut st.pending_pts, force);
                return;
            }
        };
        match r {
            Ok(out) => {
                // (Only packets out show the encoder works: a fresh one holds the
                // first pictures, and failing after them it reopened for ever.)
                if !out.is_empty() {
                    st.hdr_errors = 0;
                }
                self.send_video(st, out);
            }
            Err(err) => {
                st.hdr_errors += 1;
                if st.hdr_errors >= 3 {
                    log(&format!(
                        "gateway: video encode (10-bit): {err}; 8 bits, SDR, from now"
                    ));
                    st.hdr_failed = true;
                } else {
                    log(&format!(
                        "gateway: video encode (10-bit): {err}; the encoder opened again"
                    ));
                }
                st.venc = None;
            }
        }
    }

    /// 8 bits. On the application's GPU (§E.27): drawn into the encoder there, scaled on
    /// the way; else its samples (read back once when it came without them), scaled here
    /// when the output has a size of its own.
    fn encode_sdr(
        &self,
        st: &mut EncodeState,
        f: TappedFrame,
        pts: i64,
        force: bool,
        (w, h): (usize, usize),
        ff_cpu_fallback: bool,
    ) {
        let (e, _, _) = st.venc.as_mut().unwrap();
        #[cfg(feature = "gpu")]
        let hand = f
            .gpu
            .as_ref()
            .and_then(|_| self.gpu.lock_ok().as_ref().and_then(|g| g()));
        #[cfg(feature = "gpu")]
        let on_gpu = match (&f.gpu, &hand) {
            (Some(pic), Some(hand)) => e.encode_gpu(pic, hand, pts, force),
            _ => None,
        };
        #[cfg(not(feature = "gpu"))]
        let on_gpu: Option<io::Result<Vec<idn_open_protocol::codec::Encoded>>> = None;
        let result = match on_gpu {
            Some(r) => r,
            None => {
                #[cfg(feature = "gpu")]
                let f = match (&f.gpu, &hand) {
                    (Some(pic), Some(hand))
                        if f.planes.first().is_some_and(|p| p.data.is_empty()) =>
                    {
                        match read_back(&f, pic, hand) {
                            Ok(r) => r,
                            Err(e) => {
                                log(&format!("gateway: reading a picture back: {e}"));
                                self.drop_picture(&mut st.pending_pts, force);
                                return;
                            }
                        }
                    }
                    // On the GPU only, and the output gone with its GPU: nothing to
                    // read it back with.
                    (Some(_), None) if f.planes.first().is_some_and(|p| p.data.is_empty()) => {
                        self.drop_picture(&mut st.pending_pts, force);
                        return;
                    }
                    _ => f,
                };
                // An HDR output in 8 bits (an RTMP H.264 stream, no 10-bit encoder):
                // its 8-bit planes are PQ/HLG-coded, so tone-mapped to SDR BT.709
                // first, as SDR screens show it.
                let hdr_now = (*self.hdr.lock_ok()).filter(|_| f.precise.is_some());
                let f = match hdr_now {
                    Some(t) => {
                        let mut g = f.clone();
                        g.planes = Arc::new(hdr_to_sdr(&f, t));
                        g.precise = None;
                        std::borrow::Cow::Owned(g)
                    }
                    None => std::borrow::Cow::Borrowed(&f),
                };
                let planes = if (w, h) == (f.width, f.height) {
                    f.planes.clone()
                } else {
                    match scale(&f, w, h, &mut st.scaler, &mut st.scaled) {
                        Ok(p) => Arc::new(p),
                        Err(e) => {
                            log(&format!("gateway: scaling: {e}"));
                            // As the 16-bit path: this picture's pts out, and a
                            // keyframe asked for still asked for.
                            self.drop_picture(&mut st.pending_pts, force);
                            return;
                        }
                    }
                };
                e.encode(&planes, f.layout, pts, force)
            }
        };
        match result {
            Ok(out) => {
                st.gpu_errors = 0;
                self.send_video(st, out)
            }
            Err(err) => {
                log(&format!("gateway: video encode: {err}"));
                st.venc = None;
                // A GPU encoder that opens but fails on every picture (a size its
                // driver won't take): the CPU's after three, not reopened each picture.
                if st.on_cpu == Some(false) {
                    st.gpu_errors += 1;
                    if st.gpu_errors >= 3 && ff_cpu_fallback {
                        log("gateway: the GPU's encoder keeps failing: the CPU's instead");
                        st.on_cpu = Some(true);
                        st.gpu_errors = 0;
                    }
                }
            }
        }
    }

    /// A picture not encoded after all: its pts out of the queue, and a keyframe asked
    /// for still asked for.
    fn drop_picture(&self, pending_pts: &mut VecDeque<i64>, force: bool) {
        pending_pts.pop_back();
        if force {
            self.keyframe.store(true, Ordering::Relaxed);
        }
    }

    /// The video packets out to the destinations, each with its picture's pts; the new
    /// encoder's parameter sets in front of the first keyframe after a change of bit
    /// rate.
    fn send_video(&self, st: &mut EncodeState, out: Vec<idn_open_protocol::codec::Encoded>) {
        for p in out {
            let pts = st.pending_pts.pop_front().unwrap_or(st.last_vpts);
            let data = match st.headers.take_if(|_| p.keyframe) {
                Some(mut hd) => {
                    hd.extend_from_slice(&p.data);
                    hd
                }
                None => p.data,
            };
            self.distribute(Pkt {
                made: Instant::now(),
                video: true,
                track: 0,
                data,
                pts,
                key: p.keyframe,
            });
        }
    }
}

/// Samples of silence for one picture's time at `fps`: a picture's worth, less how far
/// the encoder's sample clock is ahead of the picture's timestamp (`drift`), so that the
/// count follows the pictures' timestamps exactly in the long run (a block truncated to
/// 800 samples at 59.94 fell 48 a second behind until the clock jumped, leaving a hole).
fn silence_len(rate: u32, fps: f64, drift: i64) -> usize {
    let per = (rate as f64 / fps.max(1.0)).round() as i64;
    (per - drift).clamp(0, 2 * per) as usize
}

/// What the encode loop keeps from frame to frame.
///
/// The fields are in the reverse of the order they were made in, so they are dropped
/// (the encoders, scalers and frames freed) last made, first freed.
struct EncodeState {
    idle_since: Option<Instant>,
    /// The pts of the pictures in the video encoder, oldest first.
    pending_pts: VecDeque<i64>,
    /// The parameters' version, handed to the muxers with them.
    version: u64,
    /// A small lasting step being eased out (see `line_up_sound`): +1 lengthening the
    /// blocks, −1 shortening them, 0 not.
    easing: i64,
    /// The rate the sound last came at (K7-2).
    sound_rate: Option<u32>,
    /// Streams go out at 48 kHz whatever the program's rate (§N.40): sound at another
    /// rate converted for them (a sinc filter: not the nearest-sample conversion a
    /// preview uses). A gateway only recording keeps its rate.
    to_48k: Option<(u32, usize, idn_open_protocol::audio::resample::Rate)>,
    /// The sound against its timestamps over the last second: since when, the sum of
    /// the offsets (samples) and their count.
    adrift: (Instant, i64, i64),
    /// Sound to be lined up exactly with its timestamp: the first, and after silence.
    realign: bool,
    last_audio: Option<Instant>,
    last_vpts: i64,
    t0: Option<i64>,
    /// (And for an HDR output's 16-bit pictures.)
    scaled16: Option<Frame>,
    scaler16: Option<Scaler>,
    scaled: Option<Frame>,
    scaler: Option<Scaler>,
    tracks: usize,
    /// The second and later tracks' encoders, fed in step with the first.
    extra: Vec<AacEncoder>,
    aenc: Option<AacEncoder>,
    /// After a change of bit rate: the new encoder's parameter sets, to go in front of
    /// its first keyframe (the destinations keep their connection and header).
    headers: Option<Vec<u8>>,
    /// 10-bit encode errors in a row: the encoder reopened each time, 8 bits at three.
    hdr_errors: u32,
    /// The video encoder is the CPU's: kept there (a GPU that failed isn't tried again
    /// at each new size or rate, nor swapped in under a running stream). `None`: not
    /// opened yet.
    on_cpu: Option<bool>,
    /// Encoder opens failed in a row (the destinations shown as retrying from 3).
    open_failures: u32,
    /// GPU encode errors in a row: the CPU's encoder from 3, where it may be used.
    gpu_errors: u32,
    /// No 10-bit encoder here (or it failed): the HDR output recorded or streamed in
    /// 8 bits, SDR (its 8-bit program is SDR), rather than not at all.
    hdr_failed: bool,
    /// The encoder open is 10-bit (an HDR output's 16-bit pictures, R.24).
    venc_hdr: bool,
    venc: Option<OpenEncoder>,
}

impl EncodeState {
    fn new(tracks: usize) -> Self {
        EncodeState {
            idle_since: None,
            pending_pts: VecDeque::new(),
            version: 0,
            easing: 0,
            sound_rate: None,
            to_48k: None,
            adrift: (Instant::now(), 0, 0),
            realign: true,
            last_audio: None,
            last_vpts: -1,
            t0: None,
            scaled16: None,
            scaler16: None,
            scaled: None,
            scaler: None,
            tracks,
            extra: Vec::new(),
            aenc: None,
            headers: None,
            hdr_errors: 0,
            on_cpu: None,
            open_failures: 0,
            gpu_errors: 0,
            hdr_failed: false,
            venc_hdr: false,
            venc: None,
        }
    }

    /// The first sound (and after silence) exactly where its timestamp puts it; then the
    /// sample count is the clock, the timestamps only catching a restart or a gap (over
    /// 100 ms adrift), never jitter, and a step that lasts (over 2 ms on average for a
    /// second: a source that started over, its sound moved against its pictures; at 5 ms
    /// a restart's step of 3-4 ms stayed in the recording). Returns whether the sound was
    /// lined up afresh, and the samples to skip at the block's start.
    fn line_up_sound(&mut self, pts: i64, rate: u32) -> (bool, usize) {
        let a = self.aenc.as_mut().unwrap();
        self.adrift.1 += a.drift(pts);
        self.adrift.2 += 1;
        if self.adrift.0.elapsed() >= Duration::from_secs(1) {
            // A step up to 50 ms (the program's sound buffer settling, a few
            // ms to a block: lined up at once it was a dip of that length in
            // the recording) is eased out instead; more, lined up.
            // By the second's mean, not each block's (which jitters: eased
            // by it, the pitch swung either way); eased until the
            // mean is within 0.5 ms.
            let mean = self.adrift.1 / self.adrift.2;
            if mean.abs() > rate as i64 / 500 {
                if mean.abs() <= rate as i64 / 20 {
                    self.easing = -mean.signum();
                } else {
                    self.realign = true;
                }
            } else if mean.abs() <= rate as i64 / 2000 {
                self.easing = 0;
            }
            self.adrift = (Instant::now(), 0, 0);
        }
        let realigned = std::mem::take(&mut self.realign);
        let skip = if realigned {
            self.adrift = (Instant::now(), 0, 0);
            self.easing = 0;
            a.align(pts)
        } else {
            a.sync_to(pts, rate as i64 / 10);
            0
        };
        (realigned, skip)
    }
}

/// An HDR picture's 8-bit planes (PQ or HLG, BT.2020) as SDR BT.709 planes: tone-mapped
/// as the library does for SDR screens (BT.2408's 203 nits as white).
fn hdr_to_sdr(
    f: &TappedFrame,
    t: idn_open_protocol::color::Transfer,
) -> Vec<idn_open_protocol::shq::Plane> {
    use idn_open_protocol::color::{self, AlphaMode, ColorConfig, Matrix, Primaries};
    let hdr = ColorConfig {
        matrix: Matrix::Bt2020,
        transfer: t,
        primaries: Primaries::Bt2020,
        sdr_white_nits: 203.0,
        ..ColorConfig::default()
    };
    let rgba = color::planes_to_rgba(&f.planes, f.width, f.height, AlphaMode::Opaque, &hdr);
    color::rgba_to_planes(
        &rgba,
        f.width,
        f.height,
        f.width * 4,
        f.layout,
        AlphaMode::Opaque,
        &ColorConfig::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::{fit, silence_len};

    /// Odd sizes go to an encoder rounded down to even (4:2:0 takes no odd size).
    #[test]
    fn odd_sizes_round_down_to_even() {
        assert_eq!(fit(1921, 1081, None), (1920, 1080));
        assert_eq!(fit(1280, 720, None), (1280, 720));
        assert_eq!(fit(1, 1, None), (0, 0));
    }

    /// Silence for pictures at 59.94 a second keeps to their timestamps over an hour
    /// (truncated blocks fell 48 samples a second behind).
    #[test]
    fn silence_keeps_to_the_pictures_timestamps() {
        let rate = 48_000u32;
        let fps = 60_000.0 / 1001.0;
        // The encoder's sample clock: where the next sample goes.
        let mut clock = 0i64;
        for k in 0..(60 * 60 * 60) {
            // The picture's timestamp in samples, as `encode_audio` works it out.
            let pts = k as i64 * rate as i64 * 1001 / 60_000;
            clock += silence_len(rate, fps, clock - pts) as i64;
            let next = (k + 1) as i64 * rate as i64 * 1001 / 60_000;
            assert!((clock - next).abs() <= 1, "picture {k}: {}", clock - next);
        }
        // Far ahead: none; far behind: at most two pictures' worth.
        assert_eq!(silence_len(rate, fps, 5_000), 0);
        assert_eq!(silence_len(rate, fps, -5_000), 1602);
    }
}
