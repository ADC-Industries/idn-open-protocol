//! A file's pictures: packets decoded (or passed through), the decoder switched,
//! pictures judged on time or late, decoded ahead, handed over (on the GPU too).

use super::errors::Do;
use super::*;
use idn_open_protocol::api::AudioOptions;

impl Play {
    pub(super) fn on_video_packet(&mut self, p: &ReadPacket) {
        let tb = self.vstream.as_ref().unwrap().time_base;
        if let (Some(pass), Some(pts)) = (&self.pass, p.pts) {
            if p.dts.is_some_and(|d| d != pts) {
                idn_open_protocol::log::log(
                    "player: B-frames after all: no pass-through from here",
                );
                self.ctl.status.lock_ok().pass_through = Err("the file has B-frames".into());
                self.pass = None;
            } else if let Some(data) = to_annex_b(&p.data, pass.length_size) {
                self.coded.push(
                    Self::us(tb, pts) + self.loop_offset,
                    CodedPicture {
                        codec: pass.codec,
                        keyframe: p.keyframe,
                        data,
                        extra: if p.keyframe {
                            pass.params.clone()
                        } else {
                            Vec::new()
                        },
                    },
                );
            }
        }
        // The choice moved: the other decoder from this keyframe on.
        if p.keyframe
            && self.want.is_some()
            && let Some(pts) = p.pts
        {
            self.switch_decoder(Self::us(tb, pts) + self.loop_offset);
        }
        // The retiring decoder gets the packets too, for the pictures before the switch.
        if let Some((mut old, key_t)) = self.retiring.take() {
            let _ = old.send(p);
            let mut reached = false;
            while let Ok(Some((f, ts))) = old.receive() {
                let Some(ts) = ts else { continue };
                let t = Self::us(tb, ts) + self.loop_offset;
                if t >= key_t {
                    reached = true;
                    continue;
                }
                if t < self.skip_until {
                    continue;
                }
                if let Ok(pf) = self.picture(f, t) {
                    self.queue_video(t, pf);
                }
            }
            if !reached {
                self.retiring = Some((old, key_t));
            } else if old.uses_device() && self.pick.measuring_software() {
                // The hardware one, while software is measured: kept for a switch back.
                old.flush();
                self.parked_hw = Some(old);
            }
        }
        // Resting to catch up with the sound (`picture_late`): from the next keyframe again.
        if self.catch_up != Catch::No {
            if self.catch_up == Catch::Wanted
                && let Some(d) = self.vdec.as_mut()
            {
                // What it holds would come out later still.
                d.flush();
            }
            self.catch_up = Catch::Resting;
            if !p.keyframe {
                if let Some(t) = p.pts.map(|pts| Self::us(tb, pts) + self.loop_offset) {
                    self.last_video_t = self.last_video_t.max(t);
                    if let Some(pf) = self.coded_only(t) {
                        self.queue_video(t, pf);
                    }
                }
                return;
            }
            self.catch_up = Catch::No;
        }
        // Stop / StopAfter: while nothing needs pictures, the compressed ones go as they
        // are and the decoder rests; it starts again, clean, at a keyframe.
        if matches!(self.cfg.idle, IdleDecode::Stop | IdleDecode::StopAfter(_)) {
            let t = p.pts.map(|pts| Self::us(tb, pts) + self.loop_offset);
            let idle = !self.needed();
            if idle || (self.stopped && !p.keyframe) {
                // Stopping: what the decoder holds is dropped (drained at a seam, those
                // old pictures came out seconds late and pushed the clock back).
                if !self.stopped
                    && let Some(d) = self.vdec.as_mut()
                {
                    d.flush();
                }
                self.stopped = true;
                // (Nothing decodes while stopped: the trial's parked hardware decoder lets
                // its GPU surfaces go; a switch back opens one.)
                self.parked_hw = None;
                if let Some(t) = t {
                    // (A looped file's next pass is placed after the last picture.)
                    self.last_video_t = self.last_video_t.max(t);
                    if let Some(pf) = self.coded_only(t) {
                        self.queue_video(t, pf);
                    }
                }
                return;
            }
            if self.stopped {
                if let Some(d) = self.vdec.as_mut() {
                    d.flush();
                }
                self.stopped = false;
            }
        }
        // A hardware decoder that fails before its first picture can't take this video
        // (a 4:4:4 JPEG cover, a profile it lacks): software from here, the packet again
        // when it is a keyframe (a cover is one picture: it was lost for the whole song).
        let mut retried = false;
        if p.keyframe {
            self.errors.keyframe();
        }
        'decode: loop {
            let Some(d) = self.vdec.as_mut() else { return };
            let on_gpu = d.uses_device();
            let hw_fresh = on_gpu && self.decoded == 0;
            let t_dec = Instant::now();
            let mut failed: Option<io::Error> = d.send(p).err();
            loop {
                if failed.is_some() {
                    break;
                }
                // The decoder's frame, borrowed until its next receive (nothing below
                // touches the decoder).
                let (frame, ts, gpu) = match self.vdec.as_mut().unwrap().receive_owned() {
                    Ok(Some(x)) => x,
                    Ok(None) => break,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                };
                let Some(ts) = ts else { continue };
                let t = Self::us(tb, ts) + self.loop_offset;
                if t < self.skip_until {
                    continue;
                }
                self.last_video_t = self.last_video_t.max(t);
                // A picture already past its time: the decoder holds pictures back (frame
                // threads, B-frames) longer than the read-ahead. Push the clock back by the
                // lateness, so that the sound waiting in the queue is delayed by the same
                // amount and stays with the picture (sound 0.2 s early at NDI
                // receivers).
                let mut late_ms = 0.0;
                if self.clock_started && !self.paused {
                    let now_media = self.now_media();
                    if t < now_media {
                        let late = Duration::from_micros((now_media - t) as u64);
                        late_ms = late.as_secs_f64() * 1e3;
                        self.picture_late(late);
                    }
                }
                let hardware = gpu;
                // The hardware decoder gives pictures decoded in software: the GPU can't
                // take this video. Said once, and nothing measured (the measuring waited for
                // GPU pictures, and the decoder was opened again at each keyframe).
                if !gpu
                    && self.pick.mode() == Way::Gpu
                    && let Some(d) = self.vdec.as_ref().filter(|d| d.uses_device())
                {
                    idn_open_protocol::log::log(&format!(
                        "player: {}",
                        crate::line_refused(&self.vname, &d.video_format(&frame))
                    ));
                    self.pick.gpu_failed();
                    self.want = None;
                    self.errors.stay_in_software();
                }
                self.take_picture(frame, gpu, t);
                let mut st = self.ctl.status.lock_ok();
                if st.decoder.is_none() {
                    st.decoder = Some(format!(
                        "{} ({})",
                        self.vstream
                            .as_ref()
                            .map_or("video".into(), |s| codec_name(s.codec_id)),
                        match (hardware, &self.downloads, self.ff.hw_decode.as_deref()) {
                            (true, Some(dl), Some(hw)) => {
                                format!("{}, {} downloading at once", hw.name, dl.depth())
                            }
                            (true, _, Some(hw)) => hw.name.into(),
                            _ => "software".into(),
                        }
                    ));
                }
                // With download helpers, their time is counted when they finish (the
                // decoding's own, here, goes to their timing log).
                match self.downloads.as_mut().filter(|_| hardware) {
                    Some(dl) => dl.add_decode(t_dec.elapsed().as_secs_f64()),
                    None => {
                        st.decode_ms = st.decode_ms * 0.9 + t_dec.elapsed().as_secs_f64() * 100.0
                    }
                }
                drop(st);
                // The work on it: decoding (and converting) here, and its share of the
                // download helpers' time (they work on several at once).
                let work = t_dec.elapsed().as_secs_f64()
                    + self
                        .downloads
                        .as_ref()
                        .filter(|_| hardware)
                        .map_or(0.0, |d| d.share());
                self.decoded += 1;
                self.played += 1;
                self.judge(hardware, work, late_ms);
            }
            if let Some(e) = failed {
                if hw_fresh && !retried && self.software_now(&e) {
                    retried = true;
                    self.ctl.status.lock_ok().video_errors += 1;
                    if p.keyframe {
                        continue 'decode;
                    }
                } else {
                    self.video_failed(&e, on_gpu);
                }
            }
            break;
        }
    }

    /// A picture couldn't be decoded or converted, `on_gpu` or in software: counted, and
    /// said as [`Errors`] has it. The GPU left for good after three keyframes in a row.
    pub(super) fn video_failed(&mut self, e: &io::Error, on_gpu: bool) {
        self.ctl.status.lock_ok().video_errors += 1;
        match self.errors.failed(&self.vname, e, on_gpu) {
            Do::Count => {}
            Do::Say(line) => idn_open_protocol::log::log(&line),
            Do::LeaveGpu if self.software_now(e) => {
                // The new decoder starts at a keyframe.
                self.catch_up = Catch::Resting;
            }
            Do::LeaveGpu => idn_open_protocol::log::log(&format!("player: {e}")),
        }
    }

    /// The output described as the file's first decoded picture says it is, before that
    /// picture goes out: the container (all there is until then) may leave the pixel
    /// format or the colours out, or say others than the pictures' own, and the output
    /// kept its description of BT.709 in 8 bits.
    fn say_colour(&mut self, frame: &Frame) {
        if !std::mem::take(&mut self.describe) || self.ctl.stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(s) = self.vstream.as_ref() else {
            return;
        };
        let d = or_stream(frame.description(), &stream_description(s));
        let mut c = idn_open_protocol::color::ColorConfig::default();
        describe(&d, &mut c);
        self.out.set_color(&c);
        self.out.set_bits(sent_bits(d.format, self.cfg.ten_bit));
    }

    /// A decoded picture of time `t`: to the download helpers when it is on the GPU and
    /// they run, else downloaded (if need be) and converted here; queued either way.
    pub(super) fn take_picture(&mut self, frame: Frame, gpu: bool, t: i64) {
        self.say_colour(&frame);
        // Warm: decoded, but left where it is while nothing needs it.
        if self.cfg.idle == IdleDecode::Warm
            && !self.needed()
            && let Some(pf) = self.coded_only(t)
        {
            drop(frame); // (a GPU surface goes back to the decoder)
            return self.queue_video(t, pf);
        }
        // Above the rate wanted: only the compressed picture, if anything passes it.
        if let Some(th) = &mut self.thin {
            th.arrived(t * 10);
            if !th.keep(t * 10) {
                drop(frame);
                if let Some(pf) = self.coded_only(t) {
                    self.queue_video(t, pf);
                }
                return;
            }
        }
        // Kept on the GPU (§E.27): while only this process's inputs on the application's
        // GPU take the pictures, converted there and handed over as they are.
        #[cfg(all(feature = "gpu", target_os = "linux"))]
        let why = if gpu {
            self.out.gpu_only_why()
        } else {
            Err("")
        };
        #[cfg(all(feature = "gpu", target_os = "linux"))]
        let gpu_only = why.is_ok();
        #[cfg(all(feature = "gpu", target_os = "linux"))]
        if gpu && self.va_said != Some(gpu_only) && self.ctl.gpu.lock_ok().is_some() {
            self.va_said = Some(gpu_only);
            idn_open_protocol::log::log(&match why {
                Ok(()) => {
                    "player: pictures kept on the GPU (only this process's inputs on it take them)"
                        .to_owned()
                }
                Err(w) => format!("player: pictures downloaded ({w} takes them here)"),
            });
        }
        #[cfg(all(feature = "gpu", target_os = "linux"))]
        if gpu_only && let Some(pic) = self.on_gpu(&frame) {
            let at = &pic.planes;
            let (w, h) = (at[0].width as usize, at[0].height as usize);
            let layout = if at[1].height as usize == h {
                Fourcc::Shq2
            } else {
                Fourcc::Shq0
            };
            let sizes = crate::gpu_planes::plane_sizes(&pic);
            let coded = self.coded_for(t);
            drop(frame); // (the surface goes back to the decoder)
            let pf = PlanarFrame {
                layout,
                width: w,
                height: h,
                planes: Arc::new(sizes),
                timestamp: None,
                timecode: None,
                audio: None,
                coded,
            };
            self.errors.picture_out();
            self.pass_pictures += 1;
            self.queue.insert((t, 0), Item::VideoGpu(pf, pic));
            return;
        }
        if gpu && self.downloads.is_some() {
            // To a helper; the queue gets it when it is done.
            let coded = self.coded_for(t);
            let dl = self.downloads.as_mut().expect("checked");
            match dl.submit(t, frame, coded) {
                Ok(()) => dl.log_timing(),
                // The helpers are gone (that picture with them): downloaded here from now on.
                Err(e) => {
                    idn_open_protocol::log::log(&format!("player: {e}; pictures downloaded here"));
                    self.downloads = None;
                }
            }
            return;
        }
        match frame.downloaded(&self.sw).and_then(|f| self.picture(f, t)) {
            Ok(pf) => {
                self.errors.picture_out();
                self.queue_video(t, pf);
            }
            Err(e) => self.video_failed(&e, gpu),
        }
    }

    pub(super) fn hand_over(&mut self, k: (i64, u8)) {
        let Some(item) = self.queue.remove(&k) else {
            return;
        };
        // (Stopped while a read hung: the next item may play into this output by now.)
        if self.ctl.stop.load(Ordering::Relaxed) {
            return;
        }
        let tc = self.tc0 + k.0 * 10;
        self.last_tc = self.last_tc.max(tc);
        match item {
            Item::Video(Sent { mut frame, precise }) => {
                frame.timecode = Some(tc);
                let _ = match precise {
                    Some(p) => self.out.send_planes_precise(frame, p),
                    None => self.out.send_planes(frame),
                };
            }
            #[cfg(all(feature = "gpu", target_os = "linux"))]
            Item::VideoGpu(mut f, pic) => {
                f.timecode = Some(tc);
                if self.out.gpu_only() {
                    let _ = self.out.send_planes_gpu_only(f, pic);
                } else if let Some(hand) = self.ctl.gpu.lock_ok().clone() {
                    // Someone needs the samples since it was queued: read back, once.
                    let kept = Default::default();
                    match crate::gpu_planes::read_back(&f.planes, &pic, &hand, &kept) {
                        Ok(planes) => {
                            f.planes = Arc::new(planes);
                            let _ = self.out.send_planes(f);
                        }
                        Err(e) => idn_open_protocol::log::log(&format!(
                            "player: reading a picture back: {e}"
                        )),
                    }
                }
            }
            Item::Audio(a, coded) => {
                let _ = self.out.send_audio(
                    a,
                    AudioOptions {
                        timecode: Some(tc),
                        coded,
                        // Paced by site time (its stopwatch, §C.3): said in its clock mark.
                        paced_by_site: self.clock.source_name() == "site",
                        ..Default::default()
                    },
                );
            }
        }
        let paced_by = self.clock.source_name();
        let mut st = self.ctl.status.lock_ok();
        st.paced_by = paced_by;
        // Within the file, from its start: a looped file's media time keeps growing
        // across passes.
        st.position = Duration::from_micros(super::play_control::file_position(
            k.0,
            self.demux.start_us,
            st.duration.map(|d| d.as_micros() as u64),
            self.cfg.looped,
        ));
        if !matches!(st.state, PlayerState::Failed(_)) {
            st.state = PlayerState::Playing;
        }
    }

    /// Reopens the video decoder the way the choice moved to ([`Play::want`]), at a
    /// keyframe: what the old one still holds comes out first, then the new one starts
    /// clean from the keyframe (leading pictures of an open GOP are skipped by the
    /// decoder, as at any stream start).
    pub(super) fn switch_decoder(&mut self, key_t: i64) {
        let Some(to) = self.want.take() else {
            return;
        };
        let Some(stream) = self.vstream.as_ref() else {
            return;
        };
        let hw = self.ff.hw_decode.as_deref();
        // Back to the GPU: the trial's own hardware decoder, its GPU context already set
        // up (flushed: it starts clean at this keyframe as a new one would).
        let opened = match (to, self.parked_hw.take()) {
            (Way::Gpu, Some(mut d)) => {
                d.flush();
                Ok(d)
            }
            (Way::Gpu, None) => match hw {
                Some(hw) => FileDecoder::open(stream, Some(hw)),
                None => Err(io::Error::other("no GPU decoder here")),
            },
            (Way::Software, parked) => {
                self.parked_hw = parked;
                FileDecoder::open(stream, None)
            }
        };
        match opened {
            Ok(d) => {
                idn_open_protocol::log::log(&format!(
                    "player: {}",
                    crate::line_moved(&self.vname, to, hw.map(|h| h.name))
                ));
                self.retiring = self.vdec.take().map(|old| (old, key_t));
                self.vdec = Some(d);
                let mut st = self.ctl.status.lock_ok();
                st.decoder = None;
                st.decode_ms = 0.0;
                self.decoded = 0;
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "player: {} decoder: could not reopen it ({e}); keeping the current one",
                    self.vname
                ));
                // Fixed on what works: the GPU's won't open again, as the network
                // decoders take it; software that won't open leaves the GPU.
                match to {
                    Way::Gpu => self.pick.gpu_failed(),
                    Way::Software => self.pick.keep(Way::Gpu),
                }
            }
        }
    }

    /// The retiring decoder dropped (a loop's seam, a seek) — unless it is the trial's
    /// hardware one while software is measured: flushed and parked for the switch back
    /// (dropped, the switch back set up a new one, the sound stall again).
    pub(super) fn park_retiring(&mut self) {
        if let Some((mut old, _)) = self.retiring.take()
            && old.uses_device()
            && self.pick.measuring_software()
        {
            old.flush();
            self.parked_hw = Some(old);
        }
    }

    /// The hardware decoder failed before its first picture, or at three keyframes in a row:
    /// a software one instead, for the rest of the file. `false` if none opens.
    pub(super) fn software_now(&mut self, e: &io::Error) -> bool {
        let Some(stream) = self.vstream.as_ref() else {
            return false;
        };
        match FileDecoder::open(stream, None) {
            Ok(d) => {
                idn_open_protocol::log::log(&format!(
                    "player: {}",
                    crate::line_refused(&self.vname, e)
                ));
                self.vdec = Some(d);
                self.retiring = None;
                self.parked_hw = None;
                // Its surfaces on the application's GPU too: no picture comes from it again.
                #[cfg(all(feature = "gpu", target_os = "linux"))]
                {
                    self.va = None;
                }
                self.pick.gpu_failed();
                self.errors.stay_in_software();
                self.want = None;
                self.ctl.status.lock_ok().decoder = None;
                true
            }
            Err(_) => false,
        }
    }

    /// A picture `late` past its time. The clock is pushed back by it, so that the sound
    /// waits with the picture (the decoder's own latency at the start) — but once a file
    /// with sound plays (45 pictures decoded), the sound keeps time: pushed back at every
    /// late picture, it had a gap as long each time (555 underruns in 30 s of a 4K60 file
    /// under a switcher's 4K scene). A picture over four frames late then rests
    /// the decoder until the next keyframe, the compressed pictures going as they are, so
    /// that reading keeps the sound's pace; the pictures freeze for the rest of the GOP.
    pub(super) fn picture_late(&mut self, late: Duration) {
        if self.astream.is_some() && self.played >= 45 {
            // A decoder just switched to (the trial's switch) starting up: its first
            // pictures come late once; neither the clock nor a rest for them.
            if self.decoded < 8 {
                return;
            }
            let period = self
                .vstream
                .as_ref()
                .map_or(Duration::from_millis(33), |s| {
                    Duration::from_micros(
                        1_000_000 * s.frame_rate.1.max(1) as u64 / s.frame_rate.0.max(1) as u64,
                    )
                });
            if late > 4 * period && self.catch_up == Catch::No {
                self.catch_up = Catch::Wanted;
                self.ctl.status.lock_ok().caught_up += 1;
            }
            return;
        }
        self.wall0 += late;
        self.ctl.status.lock_ok().shifted += late;
    }

    /// `frame` (a VA-API surface) converted on the application's GPU; `None` without one,
    /// or where it can't be (said once, then downloaded as before).
    #[cfg(all(feature = "gpu", target_os = "linux"))]
    pub(super) fn on_gpu(&mut self, frame: &Frame) -> Option<idn_open_protocol::gpu::GpuPicture> {
        if self.va.is_none() {
            let hand = self.ctl.gpu.lock_ok().clone()?;
            self.va = Some(crate::va_gpu::VaToGpu::new(&hand).map_err(|e| {
                idn_open_protocol::log::log(&format!("player: {e}; pictures downloaded"));
            }));
        }
        let conv = self.va.as_mut()?.as_mut().ok()?;
        match conv.picture(frame) {
            Ok(p) => Some(p),
            Err(e) => {
                idn_open_protocol::log::log(&format!("player: {e}; pictures downloaded"));
                self.va = Some(Err(()));
                None
            }
        }
    }

    /// Queues a picture. One already past its time (the decoder or the GPU couldn't keep
    /// up, or the end of a pass took a while) holds the clock back by its lateness, so
    /// that the sound waits with it and overdue pictures don't go out in a burst, of
    /// which a receiver's connection keeps only the last.
    pub(super) fn queue_video(&mut self, t: i64, pf: Sent) {
        // (A compressed picture alone, as it was read, isn't the decoder's lateness.)
        if self.clock_started && !self.paused && !pf.frame.planes.is_empty() {
            let now_media = self.now_media();
            if t < now_media {
                self.picture_late(Duration::from_micros((now_media - t) as u64));
            }
        }
        // Only a pass's first picture is kept (a still has one): video's aren't held.
        self.pass_pictures += 1;
        match pf.bytes() {
            0 => {}
            n => self.picture_bytes = n,
        }
        self.last_picture =
            (self.pass_pictures == 1 && !pf.frame.planes.is_empty()).then(|| pf.clone());
        self.queue.insert((t, 0), Item::Video(pf));
    }

    /// The file's compressed picture of time `t` alone, for receivers passing it through
    /// while nothing needs the samples.
    pub(super) fn coded_only(&mut self, t: i64) -> Option<Sent> {
        let c = self.coded_for(t)?;
        let s = self.vstream.as_ref()?;
        let frame = PlanarFrame {
            layout: Fourcc::Shq2,
            width: s.width,
            height: s.height,
            planes: Arc::default(),
            timestamp: None,
            timecode: None,
            audio: None,
            coded: Some(c),
        };
        Some(frame.into())
    }

    /// The compressed picture of time `t`; older ones never got a picture.
    pub(super) fn coded_for(&mut self, t: i64) -> Option<CodedPicture> {
        self.coded.take_in_order(t)
    }

    /// A decoded picture as planes ([`Make::sent`]), with its compressed form when passing
    /// through.
    pub(super) fn picture(&mut self, f: FrameRef, t: i64) -> io::Result<Sent> {
        let coded = self.coded_for(t);
        let make = Make {
            rotation: self.vstream.as_ref().map_or(0, |s| s.rotation),
            ten_bit: self.cfg.ten_bit,
        };
        if let Some(s) = self.vstream.as_ref() {
            f.default_range(s.color_range);
        }
        make.sent(f, &mut self.scaler, &mut self.scaled, coded, false)
    }

    /// A picture out of the decoder, for the decoder choice ([`Pick`], the network
    /// decoders' measured choice): `work` its time here and its share of the download
    /// helpers' (seconds; a 4K30 picture took 20 ms from the GPU with its download, and two
    /// at a time kept up), `late_ms` how late it came out. Its hold-back is the work or
    /// the lateness, whichever is more; its CPU the process's since the picture before (in
    /// a program doing more, such as the switcher, its other work is about the same for
    /// either way); its format the stream's codec and size (the same whichever decoder).
    /// The file's first 45 pictures (the decoder starting, the clock settling) and
    /// pictures nothing needed (neither downloaded nor converted) aren't measured. A
    /// decision is remembered per codec, size and rate.
    pub(super) fn judge(&mut self, hardware: bool, work: f64, late_ms: f64) {
        let now = idn_open_protocol::process_cpu_time();
        let cpu = now.saturating_sub(self.cpu_mark);
        self.cpu_mark = now;
        let idle = self.cfg.idle != IdleDecode::Always && self.pass.is_some() && !self.needs.0;
        // (Nor what the GPU's decoder still gives once it is given up.)
        if self.played < 45 || idle || (hardware && self.errors.software()) {
            return;
        }
        let Some(s) = self.vstream.as_ref() else {
            return;
        };
        let period = s.frame_rate.1.max(1) as f64 / s.frame_rate.0.max(1) as f64;
        let way = if hardware { Way::Gpu } else { Way::Software };
        let r = self.pick.picture(
            (fourcc_of(&self.vname), s.width as u32, s.height as u32),
            way,
            cpu,
            work,
            (work * 1e3).max(late_ms) as f32,
            period,
        );
        if let Some(line) = r.log {
            idn_open_protocol::log::log(&format!("player: {line}"));
        }
        if let Some(decided) = r.decided {
            if self.cfg.remember_decoder {
                remember(&decoder_key(s, self.cfg.ten_bit), decided == Way::Software);
            }
            if decided == Way::Software {
                // (Its GPU surfaces let go: software from here.)
                self.parked_hw = None;
            }
        }
        // The decoder follows the choice, from the next keyframe.
        let mode = self.pick.mode();
        self.want = (mode != way).then_some(mode);
    }

    /// Media decoded ahead of now (µs).
    ///
    /// With sound and pictures, the less of the two: a file stores its sound in chunks
    /// up to a second ahead of the pictures, and reading stopped on queued sound alone
    /// left each picture to be read after its time, the lateness holding the clock back
    /// again and again (a file with AAC played at a fraction of its speed).
    pub(super) fn ahead(&mut self) -> i64 {
        let last = |kind: u8| self.queue.keys().rev().find(|k| k.1 == kind).map(|k| k.0);
        let pending = self.downloads.as_ref().and_then(|d| d.last_key());
        let video = last(0).max(pending);
        let audio = last(1);
        let last = match (self.vstream.is_some(), self.astream.is_some()) {
            (true, true) => match (video, audio) {
                (Some(v), Some(a)) => v.min(a),
                _ => return 0,
            },
            (true, false) => match video {
                Some(v) => v,
                None => return 0,
            },
            _ => match video.max(audio) {
                Some(t) => t,
                None => return 0,
            },
        };
        last - self.now_media()
    }

    /// Takes the pictures the download helpers finished; with `wait`, waits that long
    /// for one.
    pub(super) fn collect_downloads(&mut self, wait: Option<Duration>) {
        let Some(dl) = self.downloads.as_mut() else {
            return;
        };
        dl.collect(wait);
        // In the order they went in: a later picture done first waits for the earlier.
        let mut done = Vec::new();
        while let Some(d) = dl.next(false) {
            done.push(d);
        }
        for d in done {
            {
                // Its download and conversion count as decoding time.
                let mut st = self.ctl.status.lock_ok();
                st.decode_ms = st.decode_ms * 0.9 + d.timing.total() * 100.0;
            }
            match d.result {
                Ok(pf) => {
                    // (Late ones of the GPU's say nothing of the software decoder after it.)
                    if !self.errors.software() {
                        self.errors.picture_out();
                    }
                    self.queue_video(d.key, pf);
                }
                Err(e) => self.video_failed(&e, true),
            }
        }
    }

    /// Whether the pictures read ahead leave room for another within
    /// [`PlayerConfig::read_ahead_mb`] ([`room`]).
    pub(super) fn pictures_fit(&self) -> bool {
        let sizes = self.queue.values().filter_map(|i| match i {
            Item::Video(s) => Some(s.bytes()).filter(|&n| n > 0),
            _ => None,
        });
        // (Those at the helpers: as large as the last one that came back.)
        let coming = self.downloads.as_ref().map_or(0, |d| d.len());
        let coming = std::iter::repeat_n(self.picture_bytes, coming);
        room(sizes.chain(coming), self.cfg.read_ahead_mb)
    }

    /// Whether a file's sound is about to run out (under 100 ms of it queued) while more is
    /// to come: read on for it whatever the pictures take, or it has a gap. Pictures 2 s
    /// past its last sound: it is over.
    pub(super) fn sound_short(&mut self) -> bool {
        // (Paused, none is played, and media time as counted here runs on.)
        self.astream.is_some()
            && !self.paused
            && self.last_video_t - self.last_audio_t < 2_000_000
            && self.last_audio_t - self.now_media() < 100_000
    }

    /// Enough pictures on their way to the download helpers (each holds a GPU surface):
    /// twice the helpers.
    pub(super) fn downloads_full(&self) -> bool {
        self.downloads
            .as_ref()
            .is_some_and(|d| d.working() >= 2 * d.depth())
    }

    /// Whether a picture due at or before `t` is still downloading.
    pub(super) fn downloading_before(&self, t: i64) -> bool {
        self.downloads
            .as_ref()
            .and_then(|d| d.first_key())
            .is_some_and(|p| p <= t)
    }

    /// The next queued item is due within a few milliseconds: reading ahead stops so
    /// that it goes out on time (decoding a picture here takes ~10 ms at 4K, and several
    /// in a row held the hand-over up). With half of `read_ahead` (µs) or more waiting,
    /// within as long as a step of reading takes lately ([`Steps`]); with less, or the
    /// sound short, the reading comes first.
    pub(super) fn due_soon(&mut self, read_ahead: i64) -> bool {
        if !self.clock_started || self.paused {
            return false;
        }
        let Some(&(t, _)) = self.queue.keys().next() else {
            return false;
        };
        let due = self.due_at(t);
        let margin = if self.ahead() * 2 >= read_ahead && !self.sound_short() {
            self.steps.margin()
        } else {
            Steps::LEAST
        };
        due <= self.clock.elapsed() + margin
    }
}

/// How long a step of reading on (a packet read and decoded) takes: the longest of the
/// last seconds, so that none is begun that would hold up what is due meanwhile.
#[derive(Default)]
pub(super) struct Steps {
    longest: Duration,
    at: Option<Instant>,
}

impl Steps {
    /// The margin kept whatever the steps take, and the most it grows to: a step held up
    /// for longer (a disk waking, a share that doesn't answer) is no measure of the next.
    pub(super) const LEAST: Duration = Duration::from_millis(4);
    const MOST: Duration = Duration::from_millis(30);
    /// How long the longest counts.
    const KEPT: Duration = Duration::from_secs(2);

    /// A step begun at `at` took `took`.
    pub(super) fn took(&mut self, at: Instant, took: Duration) {
        let old = self.at.is_none_or(|a| at.duration_since(a) > Self::KEPT);
        if old || took >= self.longest {
            (self.longest, self.at) = (took, Some(at));
        }
    }

    /// How long before something is due no more steps are begun.
    pub(super) fn margin(&self) -> Duration {
        self.longest.clamp(Self::LEAST, Self::MOST)
    }
}

/// Whether pictures of these `sizes` (bytes) leave room for another in `mb` MB: always with
/// fewer than two, so one waits while another is shown. (The next is taken to be their mean.)
pub(super) fn room(sizes: impl Iterator<Item = usize>, mb: u32) -> bool {
    let (n, bytes) = sizes.fold((0usize, 0u64), |(n, sum), s| (n + 1, sum + s as u64));
    n < 2 || bytes + bytes / n as u64 <= u64::from(mb) * 1_000_000
}

/// A player's GPU downloads ([`crate::Downloads`], the network decoders' pool): keyed
/// by media time (µs), each with the file's compressed picture of that time, made ready to
/// send ([`Make::sent`]).
pub(super) type PlayerDownloads = crate::Downloads<Option<CodedPicture>, Sent>;

/// The player's download helpers ([`crate::download_depth`] of them) for a video made ready
/// as `make` says, whose pictures that state no range are `range`. `what` starts their
/// timing log's line.
pub(super) fn start_downloads(
    make: Make,
    range: ff::AVColorRange,
    what: String,
) -> io::Result<PlayerDownloads> {
    crate::Downloads::start("player", what, crate::download_depth(), move || {
        let sw = Frame::new()?;
        let (mut scaler, mut scaled) = (None, None);
        Ok(move |frame: Frame, _t: i64, coded: Option<CodedPicture>| {
            let t0 = Instant::now();
            let mut timing = crate::Timing::default();
            // A picture that goes out 4:2:0 (above 1080p) is made straight from the
            // mapped surface with streaming loads: FFmpeg's download copies plainly from
            // memory the CPU doesn't cache, and took the GPU's 2160p60 10-bit decode to
            // 48 ms a picture (the receive side's fix, perf queue 1).
            let mapped = frame.mapped().filter(|m| {
                let f = m.as_ref();
                sends_420(&f) && f.direct_420()
            });
            let r = match mapped {
                Some(m) => {
                    let f = m.as_ref();
                    f.default_range(range);
                    timing.download = t0.elapsed().as_secs_f64();
                    make.sent(f, &mut scaler, &mut scaled, coded, true)
                }
                None => frame.downloaded(&sw).and_then(|f| {
                    f.default_range(range);
                    timing.download = t0.elapsed().as_secs_f64();
                    make.sent(f, &mut scaler, &mut scaled, coded, false)
                }),
            };
            drop(frame); // the surface goes back to the decoder
            timing.convert = t0.elapsed().as_secs_f64() - timing.download;
            (r, timing)
        })
    })
}
