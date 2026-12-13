//! A group: one encode (video and audio) and the destinations it feeds.

use super::*;
use std::borrow::Cow;

impl Group {
    /// Sound is to be waited for at a file's start: the source has some, or it is too soon
    /// to tell (it comes a little after the pictures). A source without sound starts on
    /// its pictures at once, not three keyframes later.
    pub(super) fn expects_sound(&self) -> bool {
        self.heard_sound.load(Ordering::Relaxed) || self.started.elapsed() < Duration::from_secs(2)
    }
}

/// A frame's sound as its group encodes it: the frame's own, or converted to 48 kHz for a
/// group with streams. The frame itself is shared with the gateway's other groups, so
/// it isn't changed.
struct Sound<'a> {
    /// Planar float, one buffer per channel (may be empty); the frame's own, shared.
    audio: Cow<'a, [Samples]>,
    /// Its sample rate.
    rate: u32,
    /// The sound's own time against the frame's, 100 ns (K7-3).
    shift: i64,
}

/// `f` with its picture dropped and its sound kept (the encoder fell behind): changed in
/// place when no other group shares it, else a frame of the sound alone in its place.
fn drop_picture_keep_sound(f: &mut Arc<TappedFrame>) {
    if let Some(only) = Arc::get_mut(f) {
        only.planes = Arc::default();
        only.width = 0;
    } else {
        let sound = TappedFrame::sound(
            f.audio.clone(),
            f.sample_rate,
            f.frame_rate,
            f.timecode,
            f.timestamp,
        );
        *f = Arc::new(sound);
    }
}

impl Group {
    pub(super) fn push(&self, f: Arc<TappedFrame>) {
        let mut q = self.input.lock_ok();
        if !f.planes.is_empty()
            && q.iter().filter(|x| !x.planes.is_empty()).count() >= MAX_WAITING_PICTURES
        {
            // Keep the oldest picture's audio, drop its picture.
            if let Some(old) = q.iter_mut().find(|x| !x.planes.is_empty()) {
                drop_picture_keep_sound(old);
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
            let Some(f) = self.next_frame() else {
                continue;
            };
            let sound = self.to_48k(&mut st, &f);
            if !live {
                self.keyframe.store(true, Ordering::Relaxed);
                // Nobody to encode for: no stop of the output's to take out after it.
                st.latest = None;
                continue;
            }
            let t0 = st.origin(&f, self.settings.cut_stops, Instant::now());
            // A second's grace before silence stands in: the sound may come apart from
            // the pictures, and a little after them.
            let heard = *st.last_audio.get_or_insert_with(Instant::now);
            let rate = self.sound_rate(&mut st, &sound);
            self.open_sound_early(&mut st, &f, rate);
            if !self.encode_audio(&mut st, &f, &sound, t0, heard, rate) {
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
            self.encode_picture(&mut st, &f, (w, h), t0, ff.cpu_fallback());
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
    fn next_frame(&self) -> Option<Arc<TappedFrame>> {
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

    /// `f`'s sound as this group encodes it. A group with streams sends 48 kHz (with
    /// recordings only while the sound is at 48 kHz, K7-1): the sound converted when it
    /// comes at another rate, with its own time against the frame's (K7-3).
    fn to_48k<'a>(&self, st: &mut EncodeState, f: &'a TappedFrame) -> Sound<'a> {
        let mut sound = Sound {
            audio: Cow::Borrowed(f.audio.as_slice()),
            rate: f.sample_rate,
            shift: 0,
        };
        if self.streams.load(Ordering::Relaxed) && f.sample_rate != 48_000 && f.sample_rate > 0 {
            if !f.audio.is_empty() {
                // The block out starts where its sound was taken: before the input's end by
                // what the converter holds and its filter's delay (bug run K7-3: stamped as
                // the input, 0–480 frames read as drift, eased, and the sound settled ~5 ms
                // late).
                let (out, shift) = st.to_48k.convert(&f.audio, f.sample_rate);
                sound.shift = shift;
                sound.audio = Cow::Owned(Samples::share(out));
            }
            sound.rate = 48_000;
        }
        sound
    }

    /// The rate the sound comes at: a picture's own (48 kHz when it has no sound) says
    /// nothing, so pictures and silence keep the sound's (bug run K7-2: the first picture
    /// opened AAC at 48 kHz and the first sound reopened both encoders; a silence split a
    /// 96 kHz recording at 48 and back).
    fn sound_rate(&self, st: &mut EncodeState, sound: &Sound<'_>) -> u32 {
        if !sound.audio.is_empty() && sound.rate >= 8000 {
            st.sound_rate = Some(sound.rate);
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

    /// Audio (`sound`, `f`'s as this group has it): AAC, lined up with the video by
    /// timestamp; silence when the output has sent no sound for a second, so platforms
    /// get audio. `false` when the frame goes no further (the AAC encoder failed to open).
    fn encode_audio(
        &self,
        st: &mut EncodeState,
        f: &TappedFrame,
        sound: &Sound<'_>,
        t0: i64,
        heard: Instant,
        rate: u32,
    ) -> bool {
        let due = !sound.audio.is_empty()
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
        let pts = (f.timestamp + sound.shift - t0).max(0) * rate as i64 / 10_000_000;
        // No sound from the output for a second: silence, so platforms get audio.
        let silence;
        let mut eased: Vec<Vec<f32>> = Vec::new();
        let channels: Vec<&[f32]> = if sound.audio.is_empty() {
            let a = st.aenc.as_mut().unwrap();
            let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
            // The sound stopped a second ago and silence starts now: that second is
            // silence too. (The clock jumped over it instead: a hole of a second in
            // the sound's timestamps, which a file doesn't keep. An input's own
            // recording had its sound 0.98 s ahead of its pictures from a loss of the
            // input to the file's end: lab round 2026-12.) A longer hole (the
            // pictures stopped too, and their stamps went on) is jumped as before.
            let missed = gap_to_fill(a.synced(), a.drift(pts), rate);
            if missed == 0 {
                a.sync_to(pts, rate as i64 / 10);
                for e in &mut st.extra {
                    e.sync_to(pts, rate as i64 / 10);
                }
            }
            silence = vec![0f32; missed + silence_len(rate, fps, a.drift(pts) + missed as i64)];
            // The 48 kHz conversion started again with the sound (bug run M7-5: what
            // it held came out ahead of the sound's new start).
            st.to_48k.reset();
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
                && let Some(n) = sound.audio.first().map(|c| c.len()).filter(|&n| n >= 100)
            {
                let m = (n as i64 + st.easing * (n as i64 / 1000).max(1)) as usize;
                eased = sound.audio.iter().map(|ch| stretch(ch, m)).collect();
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
                sound
                    .audio
                    .iter()
                    .map(|c| &c[skip.min(c.len())..])
                    .collect()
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
        if st.enc.open_is_hdr() && st.venc.is_some() && f.precise.is_none() {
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
            .filter(|_| f.precise.is_some() && !self.sdr_only && st.enc.ten_bit_allowed());
        // Pictures on the application's GPU: an encoder on that device where
        // there is one (Windows: Direct3D 12), else the usual one (§E.27).
        #[cfg(feature = "gpu")]
        let on_gpu = f
            .gpu
            .as_ref()
            .filter(|_| st.enc.may_open_on_gpu(hdr.is_some()))
            .and_then(|_| self.gpu.lock_ok().as_ref().and_then(|g| g()))
            .and_then(|hand| crate::open_encoder_for_files_on_gpu(&cfg, &hand));
        #[cfg(not(feature = "gpu"))]
        let on_gpu = None;
        let side = st.enc.side(rate_only);
        let mut cpu = st.enc.on_cpu();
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
        if opened.is_ok() && st.enc.opened(opened_hdr, cpu) {
            for d in self.dests.lock_ok().iter() {
                d.encoder_trouble(None);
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
                st.enc.installed(opened_hdr);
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
                st.enc.installed(opened_hdr);
                st.headers = None;
                self.keyframe.store(true, Ordering::Relaxed);
                st.pending_pts.clear();
            }
            Err(e) if opened_hdr => {
                log(&format!(
                    "gateway: no 10-bit encoder for the HDR program ({e}): {} in 8 bits, SDR",
                    self.settings.codec.name()
                ));
                st.enc.ten_bit_open_failed();
                return false;
            }
            Err(e) => {
                log(&format!(
                    "gateway: {} encoder failed: {e}",
                    self.settings.codec.name()
                ));
                if st.enc.open_failed() {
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
        f: &TappedFrame,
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
        if st.enc.open_is_hdr() {
            self.encode_hdr(st, f, pts, force, (w, h));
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
                st.enc.ten_bit_encoded(!out.is_empty());
                self.send_video(st, out);
            }
            Err(err) => {
                if st.enc.ten_bit_encode_failed() {
                    log(&format!(
                        "gateway: video encode (10-bit): {err}; 8 bits, SDR, from now"
                    ));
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
        f: &TappedFrame,
        pts: i64,
        force: bool,
        (w, h): (usize, usize),
        ff_cpu_fallback: bool,
    ) {
        let (e, _, _) = st.venc.as_mut().unwrap();
        // An HDR output in 8 bits (an RTMP H.264 stream, no 10-bit encoder): its 8-bit
        // planes are PQ/HLG-coded, so tone-mapped to SDR BT.709 first, as SDR screens
        // show it. Such a picture is never drawn into the encoder on the GPU
        // (`Encoding::may_draw_on_gpu`).
        let hdr_now = (*self.hdr.lock_ok()).filter(|_| f.precise.is_some());
        #[cfg(feature = "gpu")]
        let hand = f
            .gpu
            .as_ref()
            .and_then(|_| self.gpu.lock_ok().as_ref().and_then(|g| g()));
        #[cfg(feature = "gpu")]
        let on_gpu = match (&f.gpu, &hand) {
            (Some(pic), Some(hand)) if Encoding::may_draw_on_gpu(hdr_now.is_some()) => {
                e.encode_gpu(pic, hand, pts, force)
            }
            _ => None,
        };
        #[cfg(not(feature = "gpu"))]
        let on_gpu: Option<io::Result<Vec<idn_open_protocol::codec::Encoded>>> = None;
        let result = match on_gpu {
            Some(r) => r,
            None => {
                // The picture's samples (only its planes are copied or made: the frame
                // is shared with the gateway's other groups).
                #[cfg(feature = "gpu")]
                let planes = match (&f.gpu, &hand) {
                    (Some(pic), Some(hand))
                        if f.planes.first().is_some_and(|p| p.data.is_empty()) =>
                    {
                        match read_back(f, pic, hand) {
                            Ok(r) => Arc::new(r),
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
                    _ => f.planes.clone(),
                };
                #[cfg(not(feature = "gpu"))]
                let planes = f.planes.clone();
                let planes = match hdr_now {
                    Some(t) => Arc::new(hdr_to_sdr(&planes, f.width, f.height, f.layout, t)),
                    None => planes,
                };
                let planes = if (w, h) == (f.width, f.height) {
                    planes
                } else {
                    match scale_planes(&planes, f.layout, w, h, &mut st.scaler, &mut st.scaled) {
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
                st.enc.eight_bit_encoded();
                self.send_video(st, out)
            }
            Err(err) => {
                log(&format!("gateway: video encode: {err}"));
                st.venc = None;
                if st.enc.eight_bit_encode_failed(ff_cpu_fallback) {
                    log("gateway: the GPU's encoder keeps failing: the CPU's instead");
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
            let pts = match p.pts {
                // The encoder says which picture it is of: those before it gave nothing
                // (taken in order, a picture the encoder dropped shifted every later
                // time by one picture).
                Some(t) => {
                    while st.pending_pts.front().is_some_and(|&q| q <= t) {
                        st.pending_pts.pop_front();
                    }
                    t
                }
                None => st.pending_pts.pop_front().unwrap_or(st.last_vpts),
            };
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

/// Silence starting where the sound stopped a while ago: the samples missed since, to
/// fill in before it (the sample clock `drift` samples ahead of the silence's time: behind
/// it by more than the 100 ms its timestamps may jitter, and by 3 s at most), else 0 (the
/// clock not lined up yet, in step, or further off: lined up by a jump).
fn gap_to_fill(synced: bool, drift: i64, rate: u32) -> usize {
    let behind = -drift;
    if synced && behind > rate as i64 / 10 && behind <= 3 * rate as i64 {
        behind as usize
    } else {
        0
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
    to_48k: crate::opus_feed::To48k,
    /// The sound against its timestamps over the last second: since when, the sum of
    /// the offsets (samples) and their count.
    adrift: (Instant, i64, i64),
    /// Sound to be lined up exactly with its timestamp: the first, and after silence.
    realign: bool,
    last_audio: Option<Instant>,
    last_vpts: i64,
    t0: Option<i64>,
    /// The latest picture's stamp (100 ns), to catch the stamps stepping back.
    last_picture_ts: Option<i64>,
    /// The latest stamp of any frame (100 ns) and when it came, to catch the stamps
    /// stepping forward.
    latest: Option<(i64, Instant)>,
    /// The latest stamp of a frame with sound.
    sound_ts: Option<i64>,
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
    /// Which video encoder opens and how it falls back.
    enc: Encoding,
    venc: Option<OpenEncoder>,
}

/// Encode errors in a row (or failed opens in a row) that move the video on: 10 bits to
/// 8, the GPU's encoder to the CPU's, the destinations shown as retrying.
const ERRORS_IN_A_ROW: u32 = 3;

/// A step back in the pictures' stamps (100 ns) past which the output's time carries on
/// from its latest instead ([`EncodeState::origin`]): the sound's own tolerance (a tenth
/// of a second), past which it was moved back and dropped.
const STEP_BACK: i64 = 1_000_000;

/// A step forward in the stamps (100 ns) past which it is looked at
/// ([`EncodeState::origin`]): half a second. Under it, a busy machine's late frames.
const STEP_FORWARD: i64 = 5_000_000;

/// Which video encoder a group opens and how it falls back: each change allowed is one
/// of the methods below.
///
/// - An HDR output's 16-bit pictures go to a 10-bit encoder ([`TenBit`]) until it fails
///   to open or fails [`ERRORS_IN_A_ROW`] encodes in a row; then 8 bits, SDR, for good.
/// - 8 bits go to the GPU's encoder or the CPU's ([`EightBit`]). Once on the CPU it stays
///   there; the GPU's moves to the CPU's after [`ERRORS_IN_A_ROW`] encode errors in a
///   row, where the CPU's may be used.
/// - Opens that failed in a row are counted: from [`ERRORS_IN_A_ROW`] the destinations
///   show the output as retrying.
///
/// An HDR picture never goes to the GPU encoder path ([`Encoding::may_open_on_gpu`],
/// [`Encoding::may_draw_on_gpu`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Encoding {
    ten_bit: TenBit,
    eight_bit: EightBit,
    /// The encoder open is 10-bit (an HDR output's 16-bit pictures, R.24).
    open_is_hdr: bool,
    /// Encoder opens failed in a row.
    open_failures: u32,
}

/// The 10-bit path of an HDR output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TenBit {
    /// Used while the output is HDR; `errors`: 10-bit encode errors in a row (the
    /// encoder opened again after each).
    Allowed { errors: u32 },
    /// No 10-bit encoder here, or it kept failing: the HDR output recorded or streamed in
    /// 8 bits, SDR (its 8-bit program is SDR), rather than not at all.
    Failed,
}

/// Where the 8-bit encoder runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EightBit {
    /// None opened yet.
    NotOpened,
    /// A GPU's encoder; `errors`: encode errors in a row (they last across its reopens).
    Gpu { errors: u32 },
    /// The CPU's, kept: a GPU that failed isn't tried again at each new size or rate, nor
    /// swapped in under a running stream.
    Cpu,
}

impl Encoding {
    /// Nothing opened yet: 10 bits allowed, the 8-bit side still to be chosen.
    fn new() -> Self {
        Encoding {
            ten_bit: TenBit::Allowed { errors: 0 },
            eight_bit: EightBit::NotOpened,
            open_is_hdr: false,
            open_failures: 0,
        }
    }

    /// Whether an HDR output's 16-bit pictures may still open a 10-bit encoder.
    fn ten_bit_allowed(&self) -> bool {
        matches!(self.ten_bit, TenBit::Allowed { .. })
    }

    /// Whether the encoder in use is 10-bit.
    fn open_is_hdr(&self) -> bool {
        self.open_is_hdr
    }

    /// Whether the 8-bit encoder is the CPU's (kept there).
    fn on_cpu(&self) -> bool {
        self.eight_bit == EightBit::Cpu
    }

    /// Whether an encoder may be opened on the application's GPU for pictures there
    /// (§E.27): never for a 10-bit encoder (`hdr`), never once on the CPU.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    fn may_open_on_gpu(&self, hdr: bool) -> bool {
        !hdr && self.eight_bit != EightBit::Cpu
    }

    /// Whether a picture may be drawn into the encoder on the GPU: never an HDR
    /// picture (`hdr_picture`). In 8 bits it must be tone-mapped first, which only the
    /// read-back path does; drawn on the GPU it went out PQ/HLG-coded, tagged BT.709:
    /// washed out.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    fn may_draw_on_gpu(hdr_picture: bool) -> bool {
        !hdr_picture
    }

    /// Where an 8-bit encoder may open: on the CPU once there; on the GPU alone for a new
    /// bit rate (`rate_only`: the destinations keep their header); else either.
    fn side(&self, rate_only: bool) -> crate::Side {
        match (self.eight_bit, rate_only) {
            (EightBit::Cpu, _) => crate::Side::Cpu,
            (_, true) => crate::Side::Gpu,
            _ => crate::Side::Any,
        }
    }

    /// An encoder opened: a 10-bit one (`hdr`: the 8-bit side unchanged), else an 8-bit
    /// one on the CPU (`cpu`) or a GPU (keeping that GPU's errors in a row). Returns
    /// whether opens had failed before it (the destinations to be told it works again).
    fn opened(&mut self, hdr: bool, cpu: bool) -> bool {
        if !hdr {
            self.eight_bit = match (cpu, self.eight_bit) {
                (true, _) => EightBit::Cpu,
                (false, EightBit::Gpu { errors }) => EightBit::Gpu { errors },
                (false, _) => EightBit::Gpu { errors: 0 },
            };
        }
        std::mem::take(&mut self.open_failures) > 0
    }

    /// The encoder just opened (10-bit: `hdr`) is the one in use now.
    fn installed(&mut self, hdr: bool) {
        self.open_is_hdr = hdr;
    }

    /// An encoder failed to open (not a new bit rate's, not a 10-bit one). Returns
    /// whether that makes [`ERRORS_IN_A_ROW`] or more in a row (the destinations shown
    /// as retrying).
    fn open_failed(&mut self) -> bool {
        self.open_failures += 1;
        self.open_failures >= ERRORS_IN_A_ROW
    }

    /// A 10-bit encoder failed to open: 8 bits, SDR, from now.
    fn ten_bit_open_failed(&mut self) {
        self.ten_bit = TenBit::Failed;
    }

    /// A picture went to the 10-bit encoder. Only packets out (`packets`) show that it
    /// works and clear its errors: a fresh one holds the first pictures, and failing
    /// after them it opened again for ever.
    fn ten_bit_encoded(&mut self, packets: bool) {
        if packets && self.ten_bit_allowed() {
            self.ten_bit = TenBit::Allowed { errors: 0 };
        }
    }

    /// A 10-bit encode failed (the encoder is opened again). Returns whether that made
    /// [`ERRORS_IN_A_ROW`] in a row: 8 bits, SDR, from now.
    fn ten_bit_encode_failed(&mut self) -> bool {
        let TenBit::Allowed { errors } = self.ten_bit else {
            return true;
        };
        let errors = errors + 1;
        if errors >= ERRORS_IN_A_ROW {
            self.ten_bit = TenBit::Failed;
            true
        } else {
            self.ten_bit = TenBit::Allowed { errors };
            false
        }
    }

    /// A picture encoded in 8 bits: a GPU's errors in a row cleared.
    fn eight_bit_encoded(&mut self) {
        if let EightBit::Gpu { .. } = self.eight_bit {
            self.eight_bit = EightBit::Gpu { errors: 0 };
        }
    }

    /// An 8-bit encode failed (the encoder is opened again). A GPU's encoder that opens
    /// but fails on every picture (a size its driver won't take) gives way to the CPU's
    /// after [`ERRORS_IN_A_ROW`] in a row where `cpu_fallback` allows it, rather than being
    /// opened again for each picture. Returns whether it moved to the CPU.
    fn eight_bit_encode_failed(&mut self, cpu_fallback: bool) -> bool {
        let EightBit::Gpu { errors } = self.eight_bit else {
            return false;
        };
        let errors = errors + 1;
        if errors >= ERRORS_IN_A_ROW && cpu_fallback {
            self.eight_bit = EightBit::Cpu;
            true
        } else {
            self.eight_bit = EightBit::Gpu { errors };
            false
        }
    }
}

impl EncodeState {
    fn new(tracks: usize) -> Self {
        EncodeState {
            idle_since: None,
            pending_pts: VecDeque::new(),
            version: 0,
            easing: 0,
            sound_rate: None,
            to_48k: crate::opus_feed::To48k::default(),
            adrift: (Instant::now(), 0, 0),
            realign: true,
            last_audio: None,
            last_vpts: -1,
            t0: None,
            last_picture_ts: None,
            latest: None,
            sound_ts: None,
            scaled16: None,
            scaler16: None,
            scaled: None,
            scaler: None,
            tracks,
            extra: Vec::new(),
            aenc: None,
            headers: None,
            enc: Encoding::new(),
            venc: None,
        }
    }

    /// The output's time origin (100 ns) for `f`: the first frame's stamp, moved when the
    /// pictures' stamps step back by over [`STEP_BACK`] (the site clock came or went, the
    /// system clock was set back) so that the output's time carries on a picture after
    /// the last. Kept, the next pictures were squeezed into a few ms and the sound
    /// dropped until the old time was passed again (bug run 2026-12). Sound alone moves
    /// nothing: it may come well behind the pictures (a writer holding it back).
    ///
    /// A step forward by over [`STEP_FORWARD`] (pictures or sound):
    /// - what the stamps moved on beyond the time that passed here (`now`, a clock nobody
    ///   sets) is a jump of the clock, and is taken out: it left a hole of its length in
    ///   the recording, and players of a stream stalled;
    /// - with `cut_stops`, where the output's sound was coming until then, the whole step
    ///   is taken out (the output stopped and came back): time carries on a picture after
    ///   the last. Not where no sound was coming: an output may send a still picture only
    ///   when it changes, and its pauses are the programme.
    ///
    /// Each cut is logged with its length, and the sound lined up afresh.
    fn origin(&mut self, f: &TappedFrame, cut_stops: bool, now: Instant) -> i64 {
        let mut t0 = *self.t0.get_or_insert(f.timestamp);
        let ts = f.timestamp;
        let period = if f.frame_rate.0 == 0 {
            0
        } else {
            10_000_000 * f.frame_rate.1.max(1) as i64 / f.frame_rate.0 as i64
        };
        match self.latest {
            Some((last, at)) if ts > last + STEP_FORWARD => {
                let step = ts - last;
                let real = i64::try_from(now.saturating_duration_since(at).as_nanos() / 100)
                    .unwrap_or(i64::MAX);
                let stopped = cut_stops && self.sound_ts.is_some_and(|s| last - s < STEP_FORWARD);
                let keep = if stopped {
                    period
                } else if step - real > STEP_FORWARD {
                    real.max(period)
                } else {
                    step
                };
                if keep < step {
                    t0 += step - keep;
                    self.t0 = Some(t0);
                    self.realign = true;
                    log(&format!(
                        "gateway: {:.1} s taken out of the time line ({})",
                        (step - keep) as f64 / 1e7,
                        if stopped {
                            "the output stopped and came back"
                        } else {
                            "the clock jumped forward"
                        }
                    ));
                }
                self.latest = Some((ts, now));
            }
            Some((last, _)) if ts < last => {}
            _ => self.latest = Some((ts, now)),
        }
        if !f.audio.is_empty() {
            self.sound_ts = Some(self.sound_ts.map_or(ts, |s| s.max(ts)));
        }
        if f.planes.is_empty() {
            return t0;
        }
        let latest = match self.last_picture_ts {
            Some(last) if ts < last - STEP_BACK => {
                t0 -= last - ts + period;
                self.t0 = Some(t0);
                // The new clock's stamps from here.
                self.latest = Some((ts, now));
                self.sound_ts = None;
                ts
            }
            Some(last) => last.max(ts),
            None => ts,
        };
        self.last_picture_ts = Some(latest);
        t0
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

/// An HDR picture's 8-bit planes (PQ or HLG, BT.2020; `width` × `height` in `layout`) as
/// SDR BT.709 planes: tone-mapped as the library does for SDR screens (BT.2408's 203
/// nits as white).
fn hdr_to_sdr(
    planes: &[idn_open_protocol::shq::Plane],
    width: usize,
    height: usize,
    layout: idn_open_protocol::shq::Fourcc,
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
    let rgba = color::planes_to_rgba(planes, width, height, AlphaMode::Opaque, &hdr);
    color::rgba_to_planes(
        &rgba,
        width,
        height,
        width * 4,
        layout,
        AlphaMode::Opaque,
        &ColorConfig::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        EightBit, EncodeState, Encoding, TenBit, drop_picture_keep_sound, fit, gap_to_fill,
        silence_len,
    };
    use idn_open_protocol::api::TappedFrame;
    use idn_open_protocol::shq::{Fourcc, Plane};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A 4 × 2 picture with two channels of sound and a caption byte.
    fn frame() -> TappedFrame {
        let plane = |width| Plane {
            width,
            height: 2,
            data: vec![128; width * 2],
        };
        let planes = Arc::new(vec![plane(4), plane(2), plane(2)]);
        let mut f = TappedFrame::picture(Fourcc::Shq2, 4, 2, planes, (30, 1), 7, 9)
            .with_audio(vec![vec![0.25; 1600], vec![-0.25; 1600]], 96_000);
        f.captions = vec![0xfc];
        f
    }

    /// A picture dropped from a group's queue (the encoder behind) keeps its sound, its
    /// rate and its times; a frame shared with another group is left as it is for that
    /// group (code review: one frame shared by every group).
    #[test]
    fn a_dropped_picture_keeps_its_sound_and_spares_other_groups() {
        // Only this group has it: changed in place.
        let mut only = Arc::new(frame());
        drop_picture_keep_sound(&mut only);
        assert!(only.planes.is_empty());
        assert_eq!(only.width, 0);
        assert_eq!(only.audio, frame().audio);
        assert_eq!(only.sample_rate, 96_000);
        assert_eq!((only.timecode, only.timestamp), (7, 9));

        // Shared: this group's entry becomes the sound alone; the other's keeps its
        // picture.
        let other = Arc::new(frame());
        let mut mine = other.clone();
        drop_picture_keep_sound(&mut mine);
        assert!(!Arc::ptr_eq(&mine, &other));
        assert!(mine.planes.is_empty());
        assert_eq!(mine.width, 0);
        assert_eq!(mine.audio, frame().audio);
        assert_eq!(mine.sample_rate, 96_000);
        assert_eq!(mine.frame_rate, (30, 1));
        assert_eq!((mine.timecode, mine.timestamp), (7, 9));
        assert_eq!(other.planes.len(), 3);
        assert_eq!(other.width, 4);
        assert_eq!(other.captions, [0xfc]);
    }

    /// 8 bits: the side is chosen by the first open; a GPU's encoder gives way to the
    /// CPU's after three encode errors in a row (they last across reopens, a picture
    /// encoded clears them), only where the CPU's may be used; once on the CPU, kept.
    #[test]
    fn the_8_bit_encoder_falls_back_to_the_cpu() {
        let mut e = Encoding::new();
        assert_eq!(e.eight_bit, EightBit::NotOpened);
        assert_eq!(e.side(false), crate::Side::Any);
        assert!(e.may_open_on_gpu(false));
        // An error before anything opened changes nothing.
        assert!(!e.eight_bit_encode_failed(true));
        assert_eq!(e.eight_bit, EightBit::NotOpened);

        assert!(!e.opened(false, false));
        e.installed(false);
        assert_eq!(e.eight_bit, EightBit::Gpu { errors: 0 });
        assert!(!e.open_is_hdr());
        assert_eq!(e.side(true), crate::Side::Gpu, "a new rate: the GPU alone");
        assert!(!e.eight_bit_encode_failed(true));
        assert!(!e.eight_bit_encode_failed(true));
        e.eight_bit_encoded();
        assert_eq!(e.eight_bit, EightBit::Gpu { errors: 0 });
        assert!(!e.eight_bit_encode_failed(true));
        // Reopened on the GPU after an error: its errors kept.
        assert!(!e.opened(false, false));
        assert!(!e.eight_bit_encode_failed(true));
        assert_eq!(e.eight_bit, EightBit::Gpu { errors: 2 });

        // Where the CPU's encoder may not be used: the GPU's, still counting.
        let mut no_cpu = e;
        assert!(!no_cpu.eight_bit_encode_failed(false));
        assert_eq!(no_cpu.eight_bit, EightBit::Gpu { errors: 3 });

        assert!(e.eight_bit_encode_failed(true));
        assert!(e.on_cpu());
        assert_eq!(
            (e.side(false), e.side(true)),
            (crate::Side::Cpu, crate::Side::Cpu)
        );
        assert!(!e.may_open_on_gpu(false));
        // Kept there: errors and a picture encoded change nothing.
        assert!(!e.eight_bit_encode_failed(true));
        e.eight_bit_encoded();
        assert!(!e.opened(false, true));
        assert_eq!(e.eight_bit, EightBit::Cpu);
    }

    /// 10 bits: three encode errors in a row, or a failed open, and 8 bits for good;
    /// packets out clear the errors, a picture held doesn't. A 10-bit open leaves the
    /// 8-bit side as it was.
    #[test]
    fn the_10_bit_encoder_falls_back_to_8_bits() {
        let mut e = Encoding::new();
        assert!(e.ten_bit_allowed());
        assert!(!e.opened(true, false));
        e.installed(true);
        assert!(e.open_is_hdr());
        assert_eq!(e.eight_bit, EightBit::NotOpened);
        assert!(!e.ten_bit_encode_failed());
        assert!(!e.ten_bit_encode_failed());
        e.ten_bit_encoded(false);
        assert_eq!(e.ten_bit, TenBit::Allowed { errors: 2 });
        e.ten_bit_encoded(true);
        assert_eq!(e.ten_bit, TenBit::Allowed { errors: 0 });
        assert!(!e.ten_bit_encode_failed());
        assert!(!e.ten_bit_encode_failed());
        assert!(e.ten_bit_encode_failed());
        assert!(!e.ten_bit_allowed());
        e.ten_bit_encoded(true);
        assert_eq!(e.ten_bit, TenBit::Failed, "for good");
        // An 8-bit encoder in its place.
        assert!(!e.opened(false, true));
        e.installed(false);
        assert!(!e.open_is_hdr() && e.on_cpu());

        let mut e = Encoding::new();
        e.ten_bit_open_failed();
        assert!(!e.ten_bit_allowed());
        assert_eq!(e.eight_bit, EightBit::NotOpened);
    }

    /// An HDR picture never goes to the GPU encoder path: no encoder opened on the GPU
    /// for 10 bits, and none drawn into on the GPU (it isn't tone-mapped there).
    #[test]
    fn hdr_pictures_never_take_the_gpu_path() {
        let mut e = Encoding::new();
        assert!(!e.may_open_on_gpu(true));
        assert!(e.may_open_on_gpu(false));
        e.opened(false, false);
        assert!(!e.may_open_on_gpu(true));
        assert!(!Encoding::may_draw_on_gpu(true));
        assert!(Encoding::may_draw_on_gpu(false));
    }

    /// Failed opens in a row: the destinations shown as retrying from the third; the
    /// next open that works says it is over and starts the count again.
    #[test]
    fn failed_opens_are_counted_until_one_works() {
        let mut e = Encoding::new();
        assert!(!e.open_failed());
        assert!(!e.open_failed());
        assert!(e.open_failed());
        assert!(e.open_failed());
        assert!(e.opened(false, true), "the trouble is over");
        assert!(!e.opened(false, true));
        assert!(!e.open_failed());
        // A 10-bit open that works ends it too.
        assert!(e.opened(true, false));
        assert!(e.on_cpu(), "the 8-bit side kept");
    }

    /// Pictures whose stamps step back (the site clock came or went) carry the output's
    /// time on a picture after the last one, not squeezed into a few ms; a small step back
    /// and sound alone, however far behind, move nothing.
    #[test]
    fn a_step_back_in_the_stamps_carries_the_time_on() {
        let mut st = EncodeState::new(1);
        let at = |ts: i64| {
            let mut f = frame();
            f.timestamp = ts;
            f
        };
        let s = 10_000_000i64; // a second, in 100 ns
        let period = s / 30;
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert_eq!(st.origin(&at(5 * s), false, now), 5 * s);
        assert_eq!(st.origin(&at(6 * s), false, later), 5 * s);
        // 2 s back: this picture comes a picture after the last (1 s in).
        let t0 = st.origin(&at(4 * s), false, later);
        assert_eq!(4 * s - t0, s + period);
        // The new clock's time goes on from there.
        assert_eq!(st.origin(&at(4 * s + period), false, later), t0);
        // 20 ms back: left alone (the pts rule keeps it rising).
        assert_eq!(st.origin(&at(4 * s + period - 200_000), false, later), t0);
        // Sound alone, 3 s behind: left alone.
        let mut sound = at(s);
        sound.planes = Arc::default();
        assert_eq!(st.origin(&sound, false, later), t0);
        assert_eq!(st.origin(&at(4 * s + 2 * period), false, later), t0);
    }

    /// Stamps stepping forward: a jump of the clock is taken out,
    /// whatever the setting; a stop of an output whose sound was coming is taken out
    /// with `cut_stops`, and kept without it; the pauses of an output without sound (a
    /// still sent when it changes) are kept; sound that comes first after a jump moves
    /// the time, and the picture after it nothing more.
    #[test]
    fn a_step_forward_in_the_stamps_is_taken_out() {
        let s = 10_000_000i64;
        let period = s / 30;
        let at = |ts: i64, sound: bool| {
            let mut f = frame();
            f.timestamp = ts;
            f.audio = if sound {
                idn_open_protocol::api::Samples::share(vec![vec![0.0; 480]; 2])
            } else {
                Vec::new()
            };
            f
        };
        let now = Instant::now();
        let after = |ms: u64| now + Duration::from_millis(ms);

        // The clock jumps 40 s ahead between two pictures a period apart: no hole, and
        // only what passed here is kept (off and on alike; no sound here).
        for cut in [false, true] {
            let mut st = EncodeState::new(1);
            assert_eq!(st.origin(&at(5 * s, false), cut, now), 5 * s);
            let t0 = st.origin(&at(45 * s, false), cut, after(33));
            assert_eq!(45 * s - t0, period, "a picture on: what passed here");
            assert!(st.realign, "the sound lined up afresh");
            assert_eq!(st.origin(&at(45 * s + period, false), cut, after(66)), t0);
        }

        // A jump of 40 s over a real 2 s without pictures: the 2 s kept.
        let mut st = EncodeState::new(1);
        st.origin(&at(5 * s, false), false, now);
        let t0 = st.origin(&at(47 * s, false), false, after(2000));
        assert_eq!(47 * s - t0, 2 * s);

        // An output with sound stops for 3 s and comes back: taken out with the setting.
        let mut st = EncodeState::new(1);
        st.origin(&at(5 * s, true), true, now);
        let t0 = st.origin(&at(8 * s, true), true, after(3000));
        assert_eq!(8 * s - t0, period, "a picture after the last");
        // Without the setting: kept.
        let mut st = EncodeState::new(1);
        st.origin(&at(5 * s, true), false, now);
        assert_eq!(st.origin(&at(8 * s, true), false, after(3000)), 5 * s);

        // Without sound, a still sent 3 s after the last: its pause kept.
        let mut st = EncodeState::new(1);
        st.origin(&at(5 * s, false), true, now);
        assert_eq!(st.origin(&at(8 * s, false), true, after(3000)), 5 * s);
        // And under half a second, nothing is looked at.
        assert_eq!(
            st.origin(&at(8 * s + 4_000_000, false), true, after(3000)),
            5 * s
        );

        // Sound whose pictures stopped keeps the time running: no stretch to take out.
        let mut st = EncodeState::new(1);
        st.origin(&at(5 * s, true), true, now);
        let mut sound = at(5 * s + 4_000_000, true);
        sound.planes = Arc::default();
        assert_eq!(st.origin(&sound, true, after(400)), 5 * s);
        assert_eq!(
            st.origin(&at(5 * s + 8_000_000, true), true, after(800)),
            5 * s
        );

        // After a jump the sound comes first: it moves the time, the picture after it
        // nothing more.
        let mut st = EncodeState::new(1);
        st.origin(&at(5 * s, false), false, now);
        let mut sound = at(45 * s, true);
        sound.planes = Arc::default();
        let t0 = st.origin(&sound, false, after(33));
        assert_eq!(45 * s - t0, period);
        assert_eq!(
            st.origin(&at(45 * s + 100_000, false), false, after(34)),
            t0
        );
    }

    /// Odd sizes go to an encoder rounded down to even (4:2:0 takes no odd size).
    #[test]
    fn odd_sizes_round_down_to_even() {
        assert_eq!(fit(1921, 1081, None), (1920, 1080));
        assert_eq!(fit(1280, 720, None), (1280, 720));
        assert_eq!(fit(1, 1, None), (0, 0));
    }

    /// Silence for pictures at 59.94 a second keeps to their timestamps over an hour
    /// (truncated blocks fell 48 samples a second behind).
    /// The second before silence stands in is filled, not jumped (a lab check).
    #[test]
    fn the_second_before_silence_is_silence_too() {
        let rate = 48_000;
        // A second and a picture behind the silence's time: all of it filled.
        assert_eq!(gap_to_fill(true, -49_600, rate), 49_600);
        // In step, within the timestamps' jitter, or ahead: nothing.
        assert_eq!(gap_to_fill(true, -4_800, rate), 0);
        assert_eq!(gap_to_fill(true, 0, rate), 0);
        assert_eq!(gap_to_fill(true, 2_000, rate), 0);
        // Not lined up yet (a source with no sound at all), or far off: a jump as before.
        assert_eq!(gap_to_fill(false, -49_600, rate), 0);
        assert_eq!(gap_to_fill(true, -200_000, rate), 0);
        // With it filled the picture's own silence follows in step.
        let missed = gap_to_fill(true, -49_600, rate) as i64;
        assert_eq!(silence_len(rate, 30.0, -49_600 + missed), 1600);
    }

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
