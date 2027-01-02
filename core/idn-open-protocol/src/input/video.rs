//! An input's pictures: SpeedHQ decoded (here or ahead on other threads), changed
//! regions, compressed video, colour, and handing pictures over.

use super::session::DecColor;
use super::*;
use crate::codec::{Decoded, Failed};
use crate::frame::TIMECODE_SYNTHESIZE;
use crate::picture::Depth;

impl Worker {
    pub(super) fn on_video(&mut self, f: Frame, via: &'static str, received: Instant) {
        self.stat(|s| s.video_bytes += f.payload.len() as u64);
        // Whatever the format (also HX), and before any skip.
        self.session.source.last_via = via;
        let vh = match VideoHeader::parse(&f.ext) {
            Ok(h) => h,
            Err(e) => {
                self.stat(|s| s.video_errors += 1);
                return self.emit(InputEvent::Error(format!("video: bad header ({e})")));
            }
        };
        self.session.source.last_video = Some(vh.clone());
        // A first field still waiting: only its second makes a frame of it.
        if vh.field_id != 2 {
            self.forget_first_field();
        }
        if Codec::from_fourcc(vh.fourcc).is_some() || vh.fourcc == crate::regions::FOURCC {
            self.collect_ahead(true); // earlier pictures first
        }
        if let Some(codec) = Codec::from_fourcc(vh.fourcc) {
            // The size limit as for SpeedHQ (compressed pictures had
            // none; the decoder's own limit is set too, as the stream's own size counts).
            if !self.cfg.max_picture.takes(vh.width, vh.height) {
                self.stat(|s| s.video_errors += 1);
                return self.emit(InputEvent::Error(format!(
                    "video {}: {}x{} is larger than this input takes",
                    String::from_utf8_lossy(&vh.fourcc),
                    vh.width,
                    vh.height
                )));
            }
            let pkt = match hx::CompressedPacket::parse(&f.payload) {
                Ok(p) => p,
                Err(e) => {
                    self.stat(|s| s.video_errors += 1);
                    return self.emit(InputEvent::Error(format!(
                        "video {}: bad compressed packet ({e})",
                        String::from_utf8_lossy(&vh.fourcc)
                    )));
                }
            };
            self.stat(|s| {
                s.video += 1;
                s.hx_keyframes += pkt.keyframe() as usize;
            });
            // Loss detection by the frame counter (§7.1.4): after a gap, or before the
            // first keyframe, discard non-keyframes and ask for a keyframe.
            let in_sequence = self
                .video
                .hx_last_counter
                .is_some_and(|c| pkt.counter == c.wrapping_add(1));
            if self.queue.hx_broken.swap(false, Ordering::Relaxed) {
                // Frames were dropped in the application queue.
                if !self.session.source.hx_need_key {
                    self.session.source.hx_wait = Some("frames dropped in the input queue");
                }
                self.session.source.hx_need_key = true;
            }
            if !pkt.keyframe() && (self.session.source.hx_need_key || !in_sequence) {
                if !self.session.source.hx_need_key {
                    self.log(format!(
                        "<- video: HX counter gap ({:?} -> {}); waiting for a keyframe",
                        self.video.hx_last_counter, pkt.counter
                    ));
                    self.session.source.hx_wait = None;
                }
                self.session.source.hx_need_key = true;
                self.stat(|s| s.hx_discarded += 1);
                // File transfers with this source's device make room (§E.12.5).
                crate::channel::video_trouble(
                    self.session
                        .link
                        .as_ref()
                        .map(|l| l.peer_fingerprint.as_str()),
                );
                self.ask_keyframe();
                self.video.hx_last_counter = Some(pkt.counter);
                return;
            }
            self.session.source.hx_need_key = false;
            self.session.source.hx_wait = None;
            self.video.hx_last_counter = Some(pkt.counter);
            // Keyframes always reach the decoder with the parameter sets in-band, also from
            // senders that put them only in the extra data (§7.1.1).
            let data = if codec == Codec::Av1 {
                std::borrow::Cow::Borrowed(pkt.data)
            } else {
                pkt.decoder_input(codec == Codec::Hevc)
            };
            if self
                .cfg
                .codec
                .as_ref()
                .is_some_and(|c| !c.pass_through && c.decoder.codecs().contains(&codec))
            {
                return self.decode_compressed(
                    codec,
                    &data,
                    pkt.keyframe(),
                    pkt.pts,
                    vh,
                    via,
                    received,
                );
            }
            let (present_at, present_site_us) = match &mut self.sync {
                Some(s) => {
                    let (at, wall) = s.when(
                        vh.timestamp,
                        vh.metadata.as_deref(),
                        Some((vh.frame_rate_n, vh.frame_rate_d)),
                        received,
                    );
                    (Some(at), Some(wall))
                }
                None => (None, None),
            };
            let ev = CompressedVideo {
                codec,
                keyframe: pkt.keyframe(),
                data: data.into_owned(),
                extra: pkt.extra.to_vec(),
                pts: pkt.pts,
                dts: pkt.dts,
                header: vh,
                received,
                present_at,
                present_site_us,
            };
            return self.emit(InputEvent::Compressed(ev));
        }
        // Changed regions (§E.15.4): a picture lost on arrival leaves the reference stale.
        if self.tx.video_lost.swap(false, Ordering::Relaxed) {
            self.session.source.reference = None;
        }
        if vh.fourcc == crate::regions::FOURCC {
            return self.on_regions(f, vh, via, received);
        }
        // A newer picture is already waiting: skip this one. Fields are skipped in pairs:
        // a first field when its second and a newer picture are waiting, then that second.
        if std::mem::take(&mut self.session.source.skip_second_field) && vh.field_id == 2 {
            self.stat(|s| s.late += 1);
            return;
        }
        // A second field whose first never came (or didn't decode): not half a picture.
        let weave = !self.cfg.raw_fields && matches!(vh.field_id, 1 | 2);
        if weave
            && vh.field_id == 2
            && !self
                .session
                .first_field
                .as_ref()
                .is_some_and(|f| one_frame(&f.vh, &vh))
        {
            self.forget_first_field();
            self.video.more_fields += 1;
            self.stat(|s| s.fields_unpaired += 1);
            return;
        }
        let waiting = self.tx.video_waiting.load(Ordering::Relaxed);
        if self.cfg.skip_late
            && ((vh.field_id == 0 && waiting > 0) || (vh.field_id == 1 && waiting > 1))
        {
            self.session.source.skip_second_field = vh.field_id == 1;
            self.stat(|s| s.late += 1);
            // Region updates that follow need this picture (§E.15.4).
            self.session.source.reference = None;
            return;
        }
        // Above the rate wanted: not decoded at all (SpeedHQ pictures stand alone). Not
        // with fields (they go in pairs) or changed regions (each is the next's reference).
        if vh.field_id == 0
            && !(self.cfg.regions && self.session.source.regions_peer)
            && let Some(t) = &mut self.session.source.thin
        {
            t.arrived(vh.timecode);
            if !t.keep(vh.timecode) {
                self.stat(|s| s.thinned += 1);
                return;
            }
        }
        if self.decodes_ahead(&vh) {
            return self.decode_ahead(f, vh, via, received);
        }
        // Pictures decoding on the side are handed over first.
        self.collect_ahead(true);
        let t_dec = Instant::now();
        self.session.source.last_via = via;
        // A decoder bug on hostile or odd input costs this one frame, not the input: a
        // panic here used to end the worker thread for good.
        let (mode, mut limits) = (self.shq_mode(&vh), self.cfg.max_picture);
        if weave {
            // The limit is the frame's: a field has half of it.
            limits.max_height /= 2;
            limits.max_pixels /= 2;
        }
        let (decoded, cpu) = crate::pool::metered(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                decode_shq(&vh.shq_params(), &f.payload, &limits, mode)
            }))
        });
        let Ok(decoded) = decoded else {
            return self.decode_failed(&vh, None, f.payload.len(), f.payload.first().copied());
        };
        match decoded {
            Ok(picture) => {
                self.session.source.dec_time += t_dec.elapsed().as_secs_f64();
                self.session.source.dec_n += 1;
                // The reference for changed regions (§E.15.4): progressive pictures only.
                self.session.source.reference =
                    (self.cfg.regions && self.session.source.regions_peer && vh.field_id == 0)
                        .then(|| picture.pooled_clone());
                if weave {
                    return self.on_field(vh, picture, cpu, via, received);
                }
                self.session.source.decode_cpu = cpu;
                self.stat(|s| s.video += 1);
                self.show(vh, picture, via, received);
            }
            Err(e) => {
                self.session.source.reference = None;
                self.decode_failed(&vh, Some(e), f.payload.len(), f.payload.first().copied());
            }
        }
    }

    /// A decoded field: the first of a frame waits for the second, which (checked by
    /// [`Worker::on_video`] to be the same frame's) completes it. The frame has the first
    /// one's times, metadata and colours: the second's message carries none (§2.4).
    fn on_field(
        &mut self,
        vh: VideoHeader,
        picture: Picture,
        cpu: Duration,
        via: &'static str,
        received: Instant,
    ) {
        if vh.field_id == 1 {
            self.video.more_fields += 1;
            self.session.first_field = Some(FirstField { vh, picture, cpu });
            return;
        }
        let Some(first) = self.session.first_field.take() else {
            return; // (cannot happen: checked before it was decoded)
        };
        let whole = weave_fields(&first.picture, &picture);
        // The fields' memory back to the decoder, for the next ones.
        first.picture.recycle();
        picture.recycle();
        let Some(whole) = whole else {
            self.video.more_fields += 1;
            return self.stat(|s| s.fields_unpaired += 2);
        };
        let mut header = first.vh;
        header.height = header.height.saturating_add(vh.height);
        header.field_id = VideoHeader::BOTH_FIELDS;
        self.session.source.decode_cpu = first.cpu + cpu;
        self.stat(|s| s.video += 1);
        self.show(header, whole, via, received);
    }

    /// Lets go of a first field whose second didn't come.
    fn forget_first_field(&mut self) {
        if let Some(f) = self.session.first_field.take() {
            f.picture.recycle();
            self.stat(|s| s.fields_unpaired += 1);
        }
    }

    /// How this SpeedHQ picture is decoded: as coefficients, with fraction bits, at half
    /// size, or as it is, the first that applies.
    pub(super) fn shq_mode(&self, vh: &VideoHeader) -> ShqMode {
        if self.as_coefficients(vh) {
            ShqMode::Coefficients(if self.above_8() {
                Depth::Sixteen
            } else {
                Depth::Eight
            })
        } else if self.precise_now() {
            ShqMode::Precise
        } else if self.half_size(vh) {
            ShqMode::Half
        } else {
            ShqMode::Plain
        }
    }

    /// Counts a picture that didn't decode and says why: the decoder failed (`None`: a
    /// panic, a bug) or the payload is bad (`bytes` long, its first byte `b0`).
    pub(super) fn decode_failed(
        &self,
        vh: &VideoHeader,
        e: Option<shq::DecodeError>,
        bytes: usize,
        b0: Option<u8>,
    ) {
        self.stat(|s| s.video_errors += 1);
        let fourcc = String::from_utf8_lossy(&vh.fourcc);
        self.emit(InputEvent::Error(match e {
            None => format!(
                "video {fourcc} {}x{}: decoder failed (internal error), frame skipped",
                vh.width, vh.height
            ),
            Some(e) => format!(
                "video {fourcc} {}x{} field {}: decode error {e} ({bytes} bytes, B0 {b0:?})",
                vh.width, vh.height, vh.field_id
            ),
        }));
    }

    /// A region update (`regions/1`, §E.15.4): the changed rectangles are decoded and
    /// pasted into the reference picture, which is handed over whole. Without a matching
    /// reference the update is dropped and a whole picture asked for.
    pub(super) fn on_regions(
        &mut self,
        f: Frame,
        mut vh: VideoHeader,
        via: &'static str,
        received: Instant,
    ) {
        let t_dec = Instant::now();
        let (w, h) = (vh.width as usize, vh.height as usize);
        let upd = match crate::regions::Update::parse(&f.payload, w, h) {
            Ok(u) => u,
            Err(e) => {
                self.session.source.reference = None;
                self.stat(|s| s.video_errors += 1);
                self.ask_refresh();
                return self.emit(InputEvent::Error(format!("video IDNR {w}x{h}: {e}")));
            }
        };
        let fits = self.session.source.reference.as_ref().is_some_and(|r| {
            (r.width, r.height) == (w, h)
                && crate::shq::Fourcc::from_bytes(upd.base) == Some(r.fourcc)
        });
        if !fits {
            self.session.source.reference = None;
            return self.ask_refresh();
        }
        vh.fourcc = upd.base;
        if let Some(v) = &mut self.session.source.last_video {
            v.fourcc = upd.base;
        }
        let (precise, limits) = (self.precise_now(), self.cfg.max_picture);
        let reference = self
            .session
            .source
            .reference
            .as_mut()
            .expect("checked above");
        let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for (r, payload) in &upd.regions {
                let p = crate::shq::VideoParams {
                    fourcc: upd.base,
                    width: r.w as u32,
                    height: r.h as u32,
                    field_id: 0,
                };
                let part = if precise {
                    crate::shq::decode_precise(&p, payload, &limits)
                } else {
                    crate::shq::decode(&p, payload, &limits)
                }
                .map_err(|e| e.to_string())?;
                if !crate::regions::paste(&mut reference.planes, w, h, *r, &part.planes) {
                    return Err(format!("region {}x{} doesn't fit its rectangle", r.w, r.h));
                }
                let pasted = match (&mut reference.precise, &part.precise) {
                    (Some(d), Some(s)) => crate::regions::paste16(d, w, h, *r, s),
                    _ => false,
                };
                if !pasted {
                    reference.precise = None;
                }
            }
            Ok(())
        }));
        let failed = match applied {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some("decoder failed (internal error)".to_owned()),
        };
        if let Some(e) = failed {
            self.session.source.reference = None;
            self.stat(|s| s.video_errors += 1);
            self.ask_refresh();
            return self.emit(InputEvent::Error(format!(
                "video IDNR {w}x{h}: {e}, frame skipped"
            )));
        }
        // Applied even when late, so that the next update still fits.
        if self.cfg.skip_late && self.tx.video_waiting.load(Ordering::Relaxed) > 0 {
            self.stat(|s| s.late += 1);
            return;
        }
        let picture = self
            .session
            .source
            .reference
            .as_ref()
            .expect("checked above")
            .pooled_clone();
        self.session.source.dec_time += t_dec.elapsed().as_secs_f64();
        self.session.source.dec_n += 1;
        self.session.source.last_via = via;
        self.stat(|s| s.video += 1);
        self.show(vh, picture, via, received);
    }

    /// Decodes compressed video with the input's decoder (§E.18.4) and hands the picture
    /// over like a SpeedHQ one. A decoder error waits for, and asks for, a keyframe.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn decode_compressed(
        &mut self,
        codec: Codec,
        data: &[u8],
        keyframe: bool,
        pts: i64,
        vh: VideoHeader,
        via: &'static str,
        received: Instant,
    ) {
        let t_dec = Instant::now();
        if self
            .session
            .source
            .decoder
            .as_ref()
            .is_none_or(|(c, _)| *c != codec)
            && !self.open_decoder(codec)
        {
            return;
        }
        if keyframe {
            self.session.source.decoding.keyframe();
        }
        let mut r = self.decode_unit(data, keyframe, pts);
        // (In software already: counted with the error below.)
        if keyframe
            && !matches!(r, Ok(Ok(_)))
            && !self.in_software()
            && self.session.source.decoding.failed(false) == Failed::LeaveGpu
            && self.open_decoder(codec)
        {
            let why = match &r {
                Ok(Err(e)) => e.to_string(),
                _ => "internal error".to_owned(),
            };
            self.log_left_gpu(codec, &why);
            self.stat(|s| s.video_errors += 1);
            self.session.source.codec_meta.clear();
            // The same keyframe again: otherwise nothing shows until the next one (seconds
            // away on many cameras).
            self.session.source.decoding.keyframe();
            r = self.decode_unit(data, keyframe, pts);
        }
        // Kept until its picture comes out: a pipelined decoder hands pictures over
        // later than their access units (Decoded::pts).
        self.session
            .source
            .codec_meta
            .push_back((pts, vh, via, received));
        if self.session.source.codec_meta.len() > 32 {
            self.session.source.codec_meta.pop_front();
        }
        self.decoded(codec, r, Some(t_dec));
    }

    /// Opens the input's decoder for `codec` in place of the one it has: on the GPU where
    /// it can, or in software once the GPU failed this video. Returns whether it opened
    /// (else said).
    fn open_decoder(&mut self, codec: Codec) -> bool {
        self.session.source.decoding.about(codec);
        let factory = self.cfg.codec.as_ref().expect("checked").decoder.clone();
        let software = self.session.source.decoding.software();
        // Given a GPU: a decoder that may keep its pictures there (§E.27).
        #[cfg(feature = "gpu")]
        let opened = match &self.cfg.gpu {
            _ if software => factory.open_software(codec),
            Some(g) => factory.open_gpu(codec, g),
            None => factory.open(codec),
        };
        #[cfg(not(feature = "gpu"))]
        let opened = if software {
            factory.open_software(codec)
        } else {
            factory.open(codec)
        };
        match opened {
            Ok(mut d) => {
                let inbox = self.tx.clone();
                self.video.decoder_wakes = d.wake_by(Arc::new(move || {
                    let _ = inbox.send(Incoming::Decoded);
                }));
                self.session.source.decoder = Some((codec, d));
                true
            }
            Err(e) => {
                self.stat(|s| s.video_errors += 1);
                self.emit(InputEvent::Error(format!(
                    "{} decoder failed to open: {e}",
                    codec.name()
                )));
                false
            }
        }
    }

    /// Whether the video is decoded in software now: the GPU given up, or the decoder says
    /// so.
    fn in_software(&self) -> bool {
        let source = &self.session.source;
        source
            .decoding
            .in_software(source.decoder.as_ref().map(|(_, d)| &**d))
    }

    fn log_left_gpu(&self, codec: Codec, why: &str) {
        self.log(format!(
            "<- video: {}",
            crate::codec::line_refused(codec.name(), &why)
        ));
    }

    /// One access unit through the open decoder (a panic there costs this one only), its
    /// picture asked for above 8 bits where such are wanted. (A decoder that can't gives 8.)
    fn decode_unit(
        &mut self,
        data: &[u8],
        keyframe: bool,
        pts: i64,
    ) -> std::thread::Result<io::Result<Option<crate::codec::Decoded>>> {
        let deep = self.precise_now();
        let (_, d) = self.session.source.decoder.as_mut().expect("opened before");
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            d.keep_depth(deep);
            d.decode(data, keyframe, pts)
        }));
        // It found the GPU can't and went on in software: the source's next decoder (after a
        // damaged picture) isn't tried on the GPU again.
        if r.is_ok() && d.gpu_refused() {
            self.session.source.decoding.stay_in_software();
        }
        r
    }

    /// Pictures a pipelined decoder finished without new input.
    pub(super) fn poll_decoder(&mut self) {
        while let Some((codec, d)) = self.session.source.decoder.as_mut() {
            let codec = *codec;
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.poll()));
            if matches!(r, Ok(Ok(None))) {
                return;
            }
            let failed = !matches!(r, Ok(Ok(_)));
            self.decoded(codec, r, None);
            if failed {
                return; // (a decoder kept after its error isn't asked again at once)
            }
        }
    }

    /// A decoder's answer: a picture, with the header of the access unit it came from,
    /// handed over like a SpeedHQ one; or an error, which waits for a keyframe.
    pub(super) fn decoded(
        &mut self,
        codec: Codec,
        r: std::thread::Result<io::Result<Option<crate::codec::Decoded>>>,
        t_dec: Option<Instant>,
    ) {
        let meta = match &r {
            Ok(Ok(Some(p))) => match p.pts {
                // Only that access unit's header: a decoder that reorders pictures
                // (B-frames) hands them over in another order than they were decoded, and
                // the headers before it in the queue may still have pictures to come (they
                // were all dropped, and with them one picture in three).
                // Headers whose pictures never come go with the queue's limit.
                Some(pts) => self
                    .session
                    .source
                    .codec_meta
                    .iter()
                    .position(|m| m.0 == pts)
                    .and_then(|i| self.session.source.codec_meta.remove(i)),
                None => self
                    .session
                    .source
                    .codec_meta
                    .pop_back()
                    .inspect(|_| self.session.source.codec_meta.clear()),
            },
            _ => self.session.source.codec_meta.back().cloned(),
        };
        let Some((_, vh, via, received)) = meta else {
            return; // a picture whose access unit is unknown (its header aged out)
        };
        let (w, h) = (vh.width as usize, vh.height as usize);
        // On the GPU (§E.27): the planes have their sizes, no samples.
        #[cfg(feature = "gpu")]
        let on_gpu = match &r {
            Ok(Ok(Some(_))) => self
                .session
                .source
                .decoder
                .as_mut()
                .and_then(|(_, d)| d.take_gpu()),
            _ => None,
        };
        #[cfg(not(feature = "gpu"))]
        let on_gpu: Option<()> = None;
        #[cfg(feature = "gpu")]
        let deep_on_gpu = on_gpu
            .as_ref()
            .is_some_and(|g| g.desc.depth == Depth::Sixteen);
        #[cfg(not(feature = "gpu"))]
        let deep_on_gpu = false;
        // In 16 bits a sample: the 8-bit planes may have their sizes alone then too.
        let sixteen = on_gpu.is_none() && matches!(&r, Ok(Ok(Some(p))) if has_sixteen(p));
        // (Asked again here: one that was on its way in the decoder since it was wanted so
        // comes in 8 bits.)
        let wanted = self.precise_now();
        let samples =
            |n: usize, len: usize| len == n || ((on_gpu.is_some() || sixteen) && len == 0);
        let picture = match r {
            Ok(Ok(None)) => return,
            Ok(Ok(Some(mut p)))
                if p.planes.len() == 3
                    && samples(p.width * p.height, p.planes[0].data.len())
                    && p.planes[1..].iter().all(|c| {
                        // 4:2:0, or 4:2:2 (a GPU decoder's, chroma every row).
                        c.width == p.width.div_ceil(2)
                            && c.height == p.planes[1].height
                            && (c.height == p.height.div_ceil(2) || c.height == p.height)
                            && samples(c.width * c.height, c.data.len())
                    }) =>
            {
                self.session.source.decoding.picture_out();
                let tags = DecColor {
                    full_range: p.full_range,
                    matrix: p.matrix,
                    transfer: p.transfer,
                    primaries: p.primaries,
                    deep: deep_on_gpu || (sixteen && wanted),
                };
                if self.session.source.dec_color_logged != Some(tags) {
                    let words = tags.words();
                    let said = |known: bool, word: String| {
                        if known { word } else { "unspecified".into() }
                    };
                    self.log(format!(
                        "<- video: {} decoder reports range {}, matrix {}, transfer {}, \
                         primaries {}; pictures of {} bits a sample",
                        codec.name(),
                        match p.full_range {
                            Some(true) => "full",
                            Some(false) => "limited",
                            None => "unspecified",
                        },
                        p.matrix.unwrap_or("unspecified"),
                        said(tags.transfer.is_some(), words.transfer),
                        said(tags.primaries.is_some(), words.primaries),
                        if tags.deep { 16 } else { 8 }
                    ));
                    self.session.source.dec_color_logged = Some(tags);
                }
                self.session.source.dec_color = Some(tags);
                let precise = p.precise.take().filter(|_| sixteen);
                // Their rounding to 8 bits, for RGBA and for an application that takes it.
                if let Some(deep) = &precise
                    && p.planes[0].data.is_empty()
                    && (!wanted || !self.cfg.precise_only || self.cfg.rgba.is_some())
                {
                    p.planes = deep.iter().map(shq::Plane16::to_8bit).collect();
                }
                Picture {
                    fourcc: if p.planes[1].height == p.height && p.height > 1 {
                        shq::Fourcc::Shq2
                    } else {
                        shq::Fourcc::Shq0
                    },
                    width: p.width,
                    height: p.height,
                    format: shq::Format::New,
                    quality: 0,
                    short_dc: false,
                    high_precision: tags.deep,
                    planes: p.planes,
                    precise: precise.filter(|_| wanted),
                    coefficients: None,
                }
            }
            other => {
                let panicked = other.is_err();
                let why = match other {
                    Ok(Err(e)) => e.to_string(),
                    Err(_) => "internal error".to_owned(),
                    _ => "a picture of the wrong shape".to_owned(),
                };
                // (Here also a keyframe whose error came later than itself: a pipelined
                // decoder.)
                let in_software = self.in_software();
                let failed = self.session.source.decoding.failed(in_software);
                let cant = matches!(failed, Failed::Cant | Failed::StillCant);
                // Kept where nothing decodes this video: a new one at every keyframe fails
                // the same way, and each said it opened.
                if panicked || !cant {
                    self.session.source.decoder = None;
                }
                if failed == Failed::LeaveGpu {
                    self.log_left_gpu(codec, &why);
                }
                self.session.source.codec_meta.clear();
                self.session.source.hx_need_key = true;
                self.session.source.hx_wait = None; // the error below says why
                self.stat(|s| s.video_errors += 1);
                self.ask_keyframe();
                return match failed {
                    Failed::StillCant => {} // said, and counted
                    Failed::Cant => self.emit(InputEvent::Error(format!(
                        "{} {w}x{h}: this video can't be decoded here ({why}); further errors \
                         are only counted until a picture comes out",
                        codec.name()
                    ))),
                    Failed::Wait | Failed::LeaveGpu => self.emit(InputEvent::Error(format!(
                        "{} {w}x{h}: decode failed ({why}); waiting for a keyframe",
                        codec.name()
                    ))),
                };
            }
        };
        if let Some(t) = t_dec {
            self.session.source.dec_time += t.elapsed().as_secs_f64();
            self.session.source.dec_n += 1;
        }
        self.session.source.last_via = via;
        // What decoded it, as its decoder says (lab: a switcher's input said `cpu` while
        // VA-API decoded it and the picture was downloaded).
        self.session.source.next_decoder = self
            .session
            .source
            .decoder
            .as_ref()
            .map_or("", |(_, d)| d.decoding());
        // On the GPU: handed over as it is, with no RGBA made from it.
        #[cfg(feature = "gpu")]
        if let Some(g) = on_gpu {
            self.session.source.next_gpu = Some(g);
            let dec_color = self.session.source.dec_color.take();
            let (color, conv) = self.picture_color(&vh, picture.height, dec_color);
            return self.deliver(vh, picture, None, color, conv, via, received);
        }
        self.show(vh, picture, via, received);
    }

    /// Asks the source for a whole picture (§E.15.4), at most every 250 ms.
    pub(super) fn ask_refresh(&mut self) {
        if self
            .session
            .source
            .refresh_asked
            .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
        {
            return;
        }
        self.session.source.refresh_asked = Some(Instant::now());
        self.stat(|s| s.region_refreshes += 1);
        self.send_both(kind::CONTROL, crate::regions::REFRESH_REQUEST);
    }

    /// A buffer the application gave back ([`Input::recycle_rgba`]), else a new one.
    pub(super) fn spare_rgba(&self) -> Vec<u8> {
        self.queue.spare_rgba.lock_ok().pop().unwrap_or_default()
    }

    pub(super) fn rgba_failed(&mut self, vh: &VideoHeader) {
        self.stat(|s| s.video_errors += 1);
        self.emit(InputEvent::Error(format!(
            "video {} {}x{}: RGBA conversion failed (internal error), frame skipped",
            String::from_utf8_lossy(&vh.fourcc),
            vh.width,
            vh.height
        )));
    }

    /// Hands a decoded picture to the application: colour, RGBA if asked for, then on
    /// arrival or at its presentation time (§E.14).
    pub(super) fn show(
        &mut self,
        vh: VideoHeader,
        picture: Picture,
        via: &'static str,
        received: Instant,
    ) {
        let dec_color = self.session.source.dec_color.take();
        let (color, conv) = self.picture_color(&vh, picture.height, dec_color);
        // Guarded like the decode: a conversion bug skips the frame, not the input.
        let rgba = match self.cfg.rgba.map(|a| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut buf = self.spare_rgba();
                planes_to_rgba_into(
                    &picture.planes,
                    picture.width,
                    picture.height,
                    a,
                    &conv,
                    &mut buf,
                );
                buf
            }))
        }) {
            None => None,
            Some(Ok(rgba)) => Some(rgba),
            Some(Err(_)) => return self.rgba_failed(&vh),
        };
        self.deliver(vh, picture, rgba, color, conv, via, received);
    }

    /// A picture's colour description, and how to convert it to RGBA.
    pub(super) fn picture_color(
        &mut self,
        vh: &VideoHeader,
        height: usize,
        dec_color: Option<DecColor>,
    ) -> (crate::ext::ColorInfo, ColorConfig) {
        let mut color = self.session.color.clone().unwrap_or_default();
        let mut named_matrix = color.apply_frame_metadata(vh.metadata.as_deref());
        // A compressed stream's own tags (VUI) stand in for x_idn_color when the sender
        // has none (§7.1.2); frame metadata naming a matrix still wins. Untagged: limited
        // range, BT.709 from 720 lines up and BT.601 below. Its transfer and primaries, where
        // the frame's metadata has no ndi_color_info at all.
        let mut tagged = false;
        if self.session.color.is_none()
            && let Some(said) = dec_color
        {
            if !vh
                .metadata
                .as_deref()
                .is_some_and(|m| m.contains("<ndi_color_info"))
            {
                let words = said.words();
                (color.transfer, color.primaries) = (words.transfer, words.primaries);
            }
            if let Some(full) = said.full_range {
                color.range = if full { "full" } else { "limited" }.into();
                tagged = true;
            }
            if !named_matrix {
                color.matrix = match said.matrix {
                    Some(m) => m,
                    None if height < 720 => "bt_601",
                    None => "bt_709",
                }
                .into();
                named_matrix = true;
            }
        }
        // Video above 8 bits has 10, where the source doesn't say more.
        if dec_color.is_some_and(|d| d.deep) {
            color.bits = color.bits.max(10);
        }
        let conv = conversion_config(
            &self.cfg.color,
            &color,
            self.session.color.is_some() || tagged,
            named_matrix.then_some(color.matrix.as_str()),
        );
        (color, conv)
    }

    /// Hands a picture over, on arrival or at its presentation time.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn deliver(
        &mut self,
        vh: VideoHeader,
        mut picture: Picture,
        rgba: Option<Vec<u8>>,
        mut color: crate::ext::ColorInfo,
        rgb: ColorConfig,
        via: &'static str,
        received: Instant,
    ) {
        // (Taken first: a picture not handed over leaves nothing for the next one.)
        let decoder = std::mem::take(&mut self.session.source.next_decoder);
        // (Its colours are the frame's, as said with it.)
        #[cfg(feature = "gpu")]
        let gpu = (self.session.source.next_gpu.take()).map(|g| g.with_color(rgb));
        // Without x_idn_color, the wrapper's high-precision bit is the only hint
        // (§3.3.1 bit 50): NDI sets it for 16-bit input. (Compressed video's bits are known.)
        if self.session.color.is_none() && picture.high_precision && color.bits <= 8 {
            color.bits = 16;
        }
        // (Coefficients made here a moment ago: nothing else holds them.)
        if let Some(c) = picture.coefficients.as_mut().and_then(Arc::get_mut) {
            c.bits = color.bits;
        }
        self.session.source.hdr_seen = color.bits > 8 || color.transfer.starts_with("bt_2100");
        self.session.source.hdr_match = self
            .cfg
            .precise_hdr
            .is_some_and(|t| crate::color::Transfer::from_name(&color.transfer) == t);
        let (ts, rate, field) = (
            vh.timestamp,
            (vh.frame_rate_n, vh.frame_rate_d),
            vh.field_id,
        );
        if self.was_overtaken(ts, via, received) {
            return;
        }
        self.session.delivered = Some((ts, via));
        self.session.overtaken = None;
        self.session.media = true;
        let ev = InputEvent::Video(VideoIn {
            color,
            header: vh,
            picture,
            rgba,
            rgb,
            via,
            received,
            // (Set as it is handed over.)
            ready: received,
            decode_cpu: std::mem::take(&mut self.session.source.decode_cpu),
            decoder,
            #[cfg(feature = "gpu")]
            gpu,
            // (Set by sync when it schedules the picture.)
            present_at: None,
            present_site_us: None,
        });
        self.present(ev, true, ts, Some(rate), field, received);
    }

    /// Never back in time when the way changes: whether the picture stamped `ts` that came by
    /// `via` is older than the last handed over, which came another way ([`OVERTAKEN`]). Not
    /// told of a source that leaves its stamps unset, each the same.
    fn was_overtaken(&mut self, ts: i64, via: &'static str, received: Instant) -> bool {
        let Some((last, way)) = self.session.delivered else {
            return false;
        };
        let unset = ts == last && (ts == 0 || ts == TIMECODE_SYNTHESIZE);
        let most = (OVERTAKEN.as_nanos() / 100) as i64;
        if way == via || ts > last || last.saturating_sub(ts) >= most || unset {
            return false;
        }
        let since = *self.session.overtaken.get_or_insert(received);
        received.saturating_duration_since(since) < OVERTAKEN
    }

    /// Pictures decoded with fraction bits, compressed video with its own depth: always when
    /// asked, or (`precise_hdr`) for a source in that HDR transfer. With
    /// `precise_coefficients` beside `precise`, only once the source is known to have more
    /// than 8 bits: an 8-bit source's pictures then stay exactly what they were.
    pub(super) fn precise_now(&self) -> bool {
        (self.cfg.precise && (!self.cfg.precise_coefficients || self.session.source.hdr_seen))
            || self.session.source.hdr_match
    }

    /// The source's pictures have more than 8 bits, or are HDR, and are wanted so: every one
    /// of its own with `precise`, those in its transfer with `precise_hdr`. (What the source
    /// is, is known from its first picture on.)
    pub(super) fn above_8(&self) -> bool {
        (self.cfg.precise && self.session.source.hdr_seen) || self.session.source.hdr_match
    }

    /// Whether this picture goes as coefficients ([`InputConfig::coefficients`]): a
    /// progressive SpeedHQ 4:2:2 or 4:2:0 frame (NDI's above 1080p) at full size, with
    /// nothing asked of its samples here (fraction bits for a source above 8 bits, unless
    /// the application makes them itself: `precise_coefficients`; RGBA; regions'
    /// references).
    pub(super) fn as_coefficients(&self, vh: &VideoHeader) -> bool {
        self.cfg.coefficients
            && (self.cfg.precise_coefficients || !self.above_8())
            && self.cfg.rgba.is_none()
            && !(self.cfg.regions && self.session.source.regions_peer)
            && vh.field_id == 0
            && matches!(&vh.fourcc, b"SHQ2" | b"SHQ7" | b"SHQ0")
            && !self.half_size(vh)
    }

    /// Whether to decode this picture at half size: [`InputConfig::max_size`] is half
    /// its size or less (the source didn't scale it, e.g. an NDI source).
    pub(super) fn half_size(&self, vh: &VideoHeader) -> bool {
        let Some((mw, mh)) = self.cfg.max_size.filter(|_| !self.above_8()) else {
            return false;
        };
        // (A field is half its frame's height.)
        let fields = if matches!(vh.field_id, 1 | 2) {
            2.0
        } else {
            1.0
        };
        let (w, h) = (vh.width.max(1) as f64, vh.height.max(1) as f64 * fields);
        (mw as f64 / w).min(mh as f64 / h) <= 0.5
    }

    /// Whether this SpeedHQ picture is decoded on the side: whole frames (fields go in
    /// pairs), and not when changed regions need each picture as their reference.
    pub(super) fn decodes_ahead(&self, vh: &VideoHeader) -> bool {
        self.cfg.parallel_decode != Some(false)
            && vh.field_id == 0
            && !(self.cfg.regions && self.session.source.regions_peer)
    }

    /// Starts decoding a picture on the side; with both threads busy, it waits as the
    /// next one (replacing an older waiting one, which is late, unless every frame is to
    /// be decoded: then this waits for a thread).
    pub(super) fn decode_ahead(
        &mut self,
        f: Frame,
        vh: VideoHeader,
        via: &'static str,
        received: Instant,
    ) {
        self.session.source.reference = None;
        if self.video.ahead.in_flight.len() >= AHEAD {
            if self.cfg.skip_late {
                if self
                    .session
                    .ahead_next
                    .replace((f, vh, via, received))
                    .is_some()
                {
                    self.stat(|s| s.late += 1);
                }
                return;
            }
            while self.video.ahead.in_flight.len() >= AHEAD {
                self.collect_one_ahead();
            }
        }
        self.dispatch_ahead(f, vh, via, received);
    }

    pub(super) fn dispatch_ahead(
        &mut self,
        f: Frame,
        vh: VideoHeader,
        via: &'static str,
        received: Instant,
    ) {
        let (color, conv) = self.picture_color(&vh, vh.height as usize, None);
        let seq = self.video.ahead.seq;
        self.video.ahead.seq += 1;
        let (mode, limits, alpha) = (self.shq_mode(&vh), self.cfg.max_picture, self.cfg.rgba);
        let params = vh.shq_params();
        let mut buf = alpha.map(|_| self.spare_rgba());
        let (results, wake) = (self.video.ahead.results.0.clone(), self.tx.clone());
        let (bytes, b0) = (f.payload.len(), f.payload.first().copied());
        let payload = f.payload;
        self.video.ahead.run(Box::new(move || {
            let t = Instant::now();
            let (picture, cpu) = crate::pool::metered(|| {
                std::panic::catch_unwind(|| decode_shq(&params, &payload, &limits, mode))
                    .map_err(|_| ())
            });
            let secs = t.elapsed().as_secs_f64(); // decoding alone, as for other pictures
            let rgba = match (&picture, alpha, buf.take()) {
                (Ok(Ok(p)), Some(a), Some(mut buf)) => Some(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        planes_to_rgba_into(&p.planes, p.width, p.height, a, &conv, &mut buf);
                        buf
                    }))
                    .map_err(|_| ()),
                ),
                _ => None,
            };
            let _ = results.send((
                seq,
                AheadDone {
                    picture,
                    rgba,
                    secs,
                    cpu,
                },
            ));
            let _ = wake.send(Incoming::Decoded);
        }));
        self.video.ahead.in_flight.push_back((
            seq,
            AheadPicture {
                vh,
                color,
                rgb: conv,
                via,
                received,
                bytes,
                b0,
                epoch: self.intake.media_epoch.load(Ordering::Relaxed),
            },
        ));
    }

    /// Hands over the pictures decoded on the side, in order, and starts the waiting
    /// one. With `all`, first waits for every picture still decoding.
    pub(super) fn collect_ahead(&mut self, all: bool) {
        while let Ok((seq, d)) = self.video.ahead.results.1.try_recv() {
            self.video.ahead.done.insert(seq, d);
        }
        self.hand_over_ahead();
        while all && !self.video.ahead.in_flight.is_empty() {
            self.collect_one_ahead();
        }
    }

    /// Waits for the oldest picture decoding on the side and hands it over.
    pub(super) fn collect_one_ahead(&mut self) {
        let Some(&(oldest, _)) = self.video.ahead.in_flight.front() else {
            return;
        };
        while !self.video.ahead.done.contains_key(&oldest) {
            match self.video.ahead.results.1.recv() {
                Ok((seq, d)) => {
                    self.video.ahead.done.insert(seq, d);
                }
                Err(_) => return, // cannot happen: `results.0` lives here
            }
        }
        self.hand_over_ahead();
    }

    pub(super) fn hand_over_ahead(&mut self) {
        while let Some(&(seq, _)) = self.video.ahead.in_flight.front() {
            let Some(d) = self.video.ahead.done.remove(&seq) else {
                break;
            };
            let (_, p) = self.video.ahead.in_flight.pop_front().expect("checked");
            self.finish_ahead(p, d);
        }
        if self.video.ahead.in_flight.len() < AHEAD
            && let Some((f, vh, via, received)) = self.session.ahead_next.take()
        {
            self.dispatch_ahead(f, vh, via, received);
        }
    }

    pub(super) fn finish_ahead(&mut self, p: AheadPicture, d: AheadDone) {
        // One of an ended session (still decoding as the route moved) isn't handed over:
        // it set the never-back-in-time mark from the last sender's clock, and the next
        // sender's pictures were dropped for up to 2 s.
        if p.epoch != self.intake.media_epoch.load(Ordering::Relaxed) {
            return;
        }
        let vh = p.vh;
        match d.picture {
            Err(()) => self.decode_failed(&vh, None, p.bytes, p.b0),
            Ok(Err(e)) => self.decode_failed(&vh, Some(e), p.bytes, p.b0),
            Ok(Ok(picture)) => {
                self.session.source.dec_time += d.secs;
                self.session.source.dec_n += 1;
                self.session.source.decode_cpu = d.cpu;
                self.stat(|s| s.video += 1);
                match d.rgba {
                    Some(Err(())) => self.rgba_failed(&vh),
                    rgba => self.deliver(
                        vh,
                        picture,
                        rgba.and_then(Result::ok),
                        p.color,
                        p.rgb,
                        p.via,
                        p.received,
                    ),
                }
            }
        }
    }
}

/// Whether a decoder's picture has all its samples in 16 bits, in planes of the sizes its
/// 8-bit ones say.
fn has_sixteen(p: &Decoded) -> bool {
    p.precise.as_ref().is_some_and(|deep| {
        deep.len() == p.planes.len()
            && (deep.first()).is_some_and(|y| (y.width, y.height) == (p.width, p.height))
            && deep.iter().zip(&p.planes).all(|(d, e)| {
                (d.width, d.height) == (e.width, e.height) && d.data.len() == d.width * d.height
            })
    })
}

/// Whether a second field (`h2`) is of the same frame as the first (`h1`): two fields of
/// one frame share its timestamp (§2.4); from a sender that stamps each, the second's
/// timecode is within a frame of the first's.
fn one_frame(h1: &VideoHeader, h2: &VideoHeader) -> bool {
    let frame = 10_000_000 * i64::from(h1.frame_rate_d.max(1)) / i64::from(h1.frame_rate_n.max(1));
    h1.timestamp == h2.timestamp || (1..frame).contains(&h2.timecode.saturating_sub(h1.timecode))
}

/// How a SpeedHQ picture is decoded (`Worker::shq_mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShqMode {
    /// As dequantised coefficients (`InputConfig::coefficients`), for samples of this depth.
    Coefficients(Depth),
    /// With fraction bits (§3.9.5).
    Precise,
    /// At half size (`InputConfig::max_size`).
    Half,
    Plain,
}

/// Decodes one SpeedHQ payload as `mode` says; a legacy payload asked for as
/// coefficients is decoded as usual (it has no fraction bits).
pub(super) fn decode_shq(
    params: &shq::VideoParams,
    payload: &[u8],
    limits: &shq::Limits,
    mode: ShqMode,
) -> Result<Picture, shq::DecodeError> {
    match mode {
        ShqMode::Coefficients(depth) => match shq::decode_coefficients(params, payload, limits) {
            Err(shq::DecodeError::Unsupported) => shq::decode(params, payload, limits),
            r => r.map(|c| Picture::from_coefficients(shq::CoefPicture { depth, ..c })),
        },
        ShqMode::Precise => shq::decode_precise(params, payload, limits),
        ShqMode::Half => shq::decode_half(params, payload, limits),
        ShqMode::Plain => shq::decode(params, payload, limits),
    }
}
