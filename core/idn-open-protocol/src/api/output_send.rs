//! An output's frames and messages: pictures handed over, taps, metadata both ways,
//! tally, live settings and statistics.

use super::*;

/// The longest side of a picture.
const MAX_SIDE: usize = crate::shq::Limits::MAX_SIDE as usize;

impl Output {
    /// The full name receivers see, `HOST (name)`.
    pub fn name(&self) -> &str {
        &self.identity().full_name
    }

    /// Its pictures' colour (primaries, transfer, matrix, bits), as configured or changed
    /// since ([`set_color`](Self::set_color)).
    pub fn color_info(&self) -> crate::ext::ColorInfo {
        self.color.lock_ok().clone()
    }

    /// Hands a frame to the output. Never blocks: if the previous frame hasn't been taken
    /// yet, it is replaced (the newest frame wins). Conversion and encoding happen on the
    /// output's own thread.
    ///
    /// Errors: [`SendError::BadFrame`] if the size, stride or buffer length don't match;
    /// [`SendError::Closed`] once the output is stopping.
    pub fn send(&self, frame: VideoFrame) -> Result<(), SendError> {
        if self.shared.stop.load(Ordering::Relaxed) {
            return Err(SendError::Closed);
        }
        if frame.width == 0
            || frame.height == 0
            || frame.width > MAX_SIDE
            || frame.height > MAX_SIDE
        {
            return Err(SendError::BadFrame(format!(
                "size {}x{}",
                frame.width, frame.height
            )));
        }
        let (w, h) = (frame.width, frame.height);
        // 16-bit Y'CbCr: Y, then interleaved Cb and Cr on every row (P216) or every other
        // row (P016).
        let sixteen = |name: &str, len: usize, chroma_rows: usize| {
            if !w.is_multiple_of(2) || len < w * h + w * chroma_rows {
                return Err(SendError::BadFrame(format!(
                    "{name}: {len} samples for {w}x{h} (even width needed)"
                )));
            }
            Ok(())
        };
        match &frame.pixels {
            Pixels::P216(p) => sixteen("P216", p.len(), h)?,
            Pixels::P016(p) => sixteen("P016", p.len(), h.div_ceil(2))?,
            Pixels::Rgba { data, stride, .. } => {
                if *stride < w * 4
                    // Checked: a huge stride must be refused here, not wrap and panic later.
                    || stride
                        .checked_mul(h - 1)
                        .and_then(|n| n.checked_add(w * 4))
                        .is_none_or(|need| data.len() < need)
                {
                    return Err(SendError::BadFrame(format!(
                        "{} bytes for {w}x{h} with stride {stride}",
                        data.len()
                    )));
                }
            }
        }
        if let Some(a) = &frame.audio {
            check_audio(a)?;
            self.tell_node_channels(a);
        }
        self.say_large(w, h);
        // Counted only once accepted.
        self.shared.submitted.fetch_add(1, Ordering::Relaxed);
        *self.shared.size.lock_ok() = (frame.width, frame.height);
        let mut frame = frame;
        let own = frame.audio.as_ref().map_or(0, |a| a.channels[0].len());
        let mut carried = 0;
        let mut slot = self.shared.slot.lock_ok();
        if let Some((old, _, _)) = slot.take() {
            self.shared.replaced.fetch_add(1, Ordering::Relaxed);
            // The replaced frame's picture is dropped, but not its audio: it goes out
            // ahead of the new frame's, when the formats allow joining them.
            frame.audio = match (old.audio, frame.audio.take()) {
                (Some(mut o), Some(n))
                    if o.sample_rate == n.sample_rate && o.channels.len() == n.channels.len() =>
                {
                    // At most a second is kept if the output falls far behind, and never
                    // more than one block may carry (check_audio), or every receiver
                    // would drop the joined block.
                    let keep = (o.sample_rate as usize)
                        .min(crate::media::MAX_AUDIO_SAMPLES)
                        .min(crate::media::MAX_AUDIO_TOTAL / o.channels.len().max(1));
                    // (Each channel taken back when nothing else holds it, else copied.)
                    for (a, b) in o.channels.iter_mut().zip(n.channels) {
                        let mut joined = std::mem::take(a).into_vec();
                        joined.extend_from_slice(&b);
                        let excess = joined.len().saturating_sub(keep);
                        joined.drain(..excess);
                        *a = joined.into();
                    }
                    Some(o)
                }
                (o, None) => o,
                (_, n) => n,
            };
            carried = frame
                .audio
                .as_ref()
                .map_or(0, |a| a.channels[0].len())
                .saturating_sub(own);
        }
        // The picture's time is when it was handed over, not when the worker gets to it.
        if frame.timestamp.is_none() {
            frame.timestamp = Some(now_100ns());
        }
        *slot = Some((frame, Instant::now(), carried));
        drop(slot);
        self.shared.ready.notify_one();
        Ok(())
    }

    /// Sends an XML metadata message to the connected receivers (those that haven't turned
    /// metadata off), e.g. a custom element for another application of yours. Never
    /// blocks; goes out at once, on each receiver's control connection. Receivers that
    /// connect later don't get it.
    ///
    /// Errors: [`SendError::BadMetadata`] if the text is empty, contains a NUL, doesn't
    /// look like XML (`<…>`) or is over 1 MB, or if 64 messages are already waiting to go
    /// out; [`SendError::Closed`] once the output is stopping.
    pub fn send_metadata(&self, xml: &str) -> Result<(), SendError> {
        if self.shared.stop.load(Ordering::Relaxed) {
            return Err(SendError::Closed);
        }
        let x = xml.trim();
        if !(x.starts_with('<') && x.ends_with('>')) || xml.contains('\0') || xml.len() > 1 << 20 {
            return Err(SendError::BadMetadata(
                "not a single XML element of up to 1 MB".into(),
            ));
        }
        if !self.sender.send_metadata(xml) {
            return Err(SendError::BadMetadata("64 messages already waiting".into()));
        }
        Ok(())
    }

    /// Whether some receiver has this output on program, and on preview (their tally).
    pub fn tally(&self) -> (bool, bool) {
        let st = self.sender.status();
        (st.on_program, st.on_preview)
    }

    /// Metadata messages receivers have sent to this output since the last call, oldest
    /// first, as (receiver name, XML). At most the latest 256 are kept. Tally and other
    /// protocol messages are handled internally and don't appear here.
    pub fn recv_metadata(&self) -> Vec<(String, String)> {
        self.recv_messages()
            .into_iter()
            .map(|m| (m.receiver, m.xml))
            .collect()
    }

    /// As [`Output::recv_metadata`], and whether each came from a device of this
    /// machine's site: over a session authenticated with the site's device certificates
    /// (`secure/2`). For commands only the site's own machines may give (a mixer's snapshot
    /// from a cue list, idn-mixer §M.21). Takes the same messages as `recv_metadata`.
    pub fn recv_messages(&self) -> Vec<ReceiverMessage> {
        std::mem::take(&mut *self.sender.metadata.lock_ok())
            .into_iter()
            .map(|(receiver, xml, trust)| ReceiverMessage {
                receiver,
                xml,
                site: trust == crate::sender::Trust::Site,
                linked: trust == crate::sender::Trust::Linked,
            })
            .collect()
    }

    /// Keyboard and mouse events receivers sent since the last call (R.25, with
    /// [`OutputConfig::remote_control`]), a message at a time in order with the receiver
    /// that sent it (for the person at the machine to allow, [`crate::remote`]), from
    /// devices of this machine's site or computers linked to it (§E.28) only, and how many
    /// messages of control came from elsewhere and were left out.
    /// Takes the messages [`Output::recv_messages`] would: an output that takes control
    /// reads its metadata here.
    pub fn recv_control(&self) -> (Vec<crate::remote::ControlFrom>, usize) {
        let (mut got, mut refused) = (Vec::new(), 0);
        for m in self.recv_messages() {
            if let Some(events) = crate::remote::from_xml(&m.xml) {
                if m.site || m.linked {
                    got.push(crate::remote::ControlFrom {
                        receiver: m.receiver,
                        events,
                    });
                } else {
                    refused += 1;
                }
            }
        }
        (got, refused)
    }

    /// As [`recv_control`](Output::recv_control), waiting up to `timeout` for some to
    /// come: control goes on as it arrives (R.25 stage 2).
    pub fn wait_control(
        &self,
        timeout: std::time::Duration,
    ) -> (Vec<crate::remote::ControlFrom>, usize) {
        let end = Instant::now() + timeout;
        loop {
            let (lock, cv) = &crate::sender::METADATA_ARRIVED;
            let seen = *lock.lock_ok();
            let got = self.recv_control();
            if !got.0.is_empty() || got.1 > 0 {
                return got;
            }
            let now = Instant::now();
            if now >= end {
                return got;
            }
            // (Anything that came after `seen` was read wakes this at once.)
            let g = lock.lock_ok();
            let _ = cv.wait_timeout_while(g, end - now, |n| *n == seen);
        }
    }

    /// Sends a Y'CbCr picture as it is, bypassing the RGBA conversion (and the one-frame
    /// mailbox: it goes out at once). For players and gateways that have planes already,
    /// such as decoded video files (`idn-ffmpeg`). With [`PlanarFrame::coded`], IDN
    /// inputs that take that codec get the compressed picture instead of a new encode.
    ///
    /// Errors: [`SendError::BadFrame`] if the planes don't match the layout and size.
    pub fn send_planes(&self, f: PlanarFrame) -> Result<(), SendError> {
        self.send_planes_by(f, true, |m| self.sender.send(m))
    }

    /// As [`send_planes`](Output::send_planes), with the same picture above 8 bits beside
    /// it: `precise` has its Y, Cb and Cr at the same sizes, 16 bits a sample (an 8-bit
    /// value v as v × 256, a 10-bit one as v × 64), and `f`'s planes the 8-bit rounding of
    /// them, for receivers and taps that take no more. For 4:2:2 (SHQ2) and 4:2:0 (SHQ0)
    /// pictures. Say the bits with [`set_bits`](Output::set_bits).
    ///
    /// Errors: [`SendError::BadFrame`] if either's planes don't match the layout and size.
    pub fn send_planes_precise(
        &self,
        f: PlanarFrame,
        precise: Arc<Vec<crate::shq::Plane16>>,
    ) -> Result<(), SendError> {
        let sizes = f.layout.plane_sizes(f.width, f.height);
        let ok = matches!(f.layout, Fourcc::Shq0 | Fourcc::Shq2)
            && !f.planes.is_empty()
            && precise.len() == sizes.len()
            && precise
                .iter()
                .zip(&sizes)
                .all(|(p, &(pw, ph))| (p.width, p.height) == (pw, ph) && p.data.len() == pw * ph);
        if !ok {
            return Err(SendError::BadFrame(format!(
                "16-bit planes don't match {}x{} {:?}",
                f.width, f.height, f.layout
            )));
        }
        self.send_planes_with(f, true, Some(precise), |m| self.sender.send(m))
    }

    /// [`send_planes`](Output::send_planes), the frame (unless compressed) sent by `send`.
    /// (`samples`: the planes have them; else their sizes alone.)
    pub(super) fn send_planes_by(
        &self,
        f: PlanarFrame,
        samples: bool,
        send: impl FnOnce(MediaFrame),
    ) -> Result<(), SendError> {
        self.send_planes_with(f, samples, None, send)
    }

    /// Says once that the pictures (`w` × `h`) are larger than receivers take unless they are
    /// told to: they are sent all the same.
    fn say_large(&self, w: usize, h: usize) {
        if !crate::shq::Limits::INPUT.takes(w as u32, h as u32)
            && !self.shared.said_large.swap(true, Ordering::Relaxed)
        {
            crate::log::log(&format!(
                "output {}: pictures of {w}x{h} are larger than IDN inputs take by default (4K): each needs a larger InputConfig::max_picture",
                self.name()
            ));
        }
    }

    /// The content id of picture `f` (with `precise` beside it): the last one's while the
    /// same planes are handed over again, else a new one (each was new, and a still picture
    /// was encoded at the full rate). New always for planes with their sizes only, which say
    /// nothing about the picture on the GPU, and for a picture that comes compressed: its
    /// compressed form is found by this id, and would be sent twice.
    pub(super) fn planes_id(
        &self,
        f: &PlanarFrame,
        samples: bool,
        precise: Option<&Arc<Vec<crate::shq::Plane16>>>,
    ) -> u64 {
        static CONTENT: AtomicU64 = AtomicU64::new(0);
        // Ids of their own (the top bit set), apart from the RGBA path's.
        let new = || (1 << 63) | CONTENT.fetch_add(1, Ordering::Relaxed);
        let mut last = self.shared.sent_planes.lock_ok();
        if !samples || f.coded.is_some() {
            *last = None;
            return new();
        }
        if let Some(l) = last.as_ref().filter(|l| l.is(f, precise)) {
            self.shared.repeated.fetch_add(1, Ordering::Relaxed);
            return l.id;
        }
        let id = new();
        *last = Some(SentPlanes {
            planes: Arc::downgrade(&f.planes),
            precise: precise.map(Arc::downgrade),
            layout: f.layout,
            size: (f.width, f.height),
            id,
        });
        id
    }

    /// [`send_planes_by`](Self::send_planes_by), with the picture's 16-bit planes beside it
    /// when there are any.
    fn send_planes_with(
        &self,
        f: PlanarFrame,
        samples: bool,
        precise: Option<Arc<Vec<crate::shq::Plane16>>>,
        send: impl FnOnce(MediaFrame),
    ) -> Result<(), SendError> {
        if self.shared.stop.load(Ordering::Relaxed) {
            return Err(SendError::Closed);
        }
        let (w, h) = (f.width, f.height);
        // The planes' sizes; with alpha (SHQ7, SHQ9) a fourth plane the luma's size (a
        // file's alpha, a stinger's, is taken here too).
        let sizes = f.layout.plane_sizes(w, h);
        // Compressed only (no planes): for a source that skips making pictures while
        // nothing needs them ([`Output::needs_pictures`]).
        let coded_only = f.planes.is_empty() && f.coded.is_some();
        let ok = w > 0
            && h > 0
            && w <= MAX_SIDE
            && h <= MAX_SIDE
            && (coded_only
                || f.planes.len() == sizes.len()
                    && f.planes.iter().zip(&sizes).all(|(p, &(pw, ph))| {
                        (p.width, p.height) == (pw, ph)
                            && p.data.len() == if samples { pw * ph } else { 0 }
                    }));
        if !ok {
            return Err(SendError::BadFrame(format!(
                "planes don't match {w}x{h} {:?}",
                f.layout
            )));
        }
        if let Some(a) = &f.audio {
            check_audio(a)?;
            self.tell_node_channels(a);
        }
        self.say_large(w, h);
        if !coded_only {
            // For the monitoring properties, as `send` does.
            *self.shared.size.lock_ok() = (w, h);
            *self.shared.layout.lock_ok() = Some(f.layout);
        }
        let content_id = self.planes_id(&f, samples, precise.as_ref());
        let format = *self.shared.format.lock_ok();
        let timecode = f.timecode.unwrap_or_else(|| self.timecode_now());
        let (audio, sample_rate) = match f.audio {
            Some(a) => (a.channels, a.sample_rate),
            None => (Vec::new(), 48_000),
        };
        let m = MediaFrame {
            captions: self.shared.captions.lock_ok().take().unwrap_or_default(),
            fourcc: f.layout,
            width: w,
            height: h,
            planes: f.planes,
            frame_rate: format.frame_rate,
            // (Fields need samples to be taken apart, and 4:2:0 has no fields, §3.10.1.)
            interlaced: format.interlaced && samples && h > 1 && f.layout != Fourcc::Shq0,
            audio,
            sample_rate,
            timecode,
            timestamp: f.timestamp.unwrap_or_else(now_100ns),
            // Site time, as sound sent alone says (§C.3): synced receivers on the same
            // grandmaster need no measured offset (§E.14.3). Goes with its sound too.
            metadata: clock_tag(),
            content_id: Some(content_id),
            precise,
            ..Default::default()
        };
        // Sent by `send` either way: a compressed picture with its picture on the GPU
        // went as `send_coded`, without it, and the switcher's input of a file got
        // neither samples nor the GPU's picture.
        if let Some(c) = f.coded {
            self.sender.note_coded(&m, c);
        }
        send(m);
        self.shared.submitted.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Closed captions to carry with the next picture sent with
    /// [`send_planes`](Output::send_planes): A/53 `cc_data` ([`crate::cea608::Captioner`]
    /// makes it a frame at a time). They reach this output's taps (a stream's or
    /// recording's encoder puts them in the video); receivers don't get them.
    pub fn caption_next(&self, cc: Vec<u8>) {
        *self.shared.captions.lock_ok() = Some(cc).filter(|c| !c.is_empty());
    }

    /// Whether anything needs this output's pictures as samples: a [`tap`](Output::tap)
    /// (one of [`tap_while`](Output::tap_while) only while it wants pictures), or a receiver
    /// getting SpeedHQ or an encode (not one passed the compressed pictures of
    /// [`PlanarFrame::coded`] as they are). While it doesn't, a source of compressed
    /// pictures (a file player) may send them without planes and skip decoding them; a
    /// receiver that then needs them gets pictures from the next one with planes.
    pub fn needs_pictures(&self) -> bool {
        self.sender.needs_pictures()
    }

    /// Whether anything takes this output's pictures now: a [`tap`](Output::tap) (one of
    /// [`tap_while`](Output::tap_while) only while it wants pictures), a receiver that asked
    /// for them, or multicast with a receiver on it. For a source whose pictures cost work
    /// to make: asked for each picture, on the thread that makes it, a receiver gets the
    /// next one after it asked. ([`needs_pictures`](Output::needs_pictures) and
    /// [`samples_wanted`](Output::samples_wanted) are for sources that go on sending
    /// something meanwhile: they count a receiver only once it has had a frame, and one sent
    /// nothing would stay black.) Its sound goes on being sent.
    pub fn pictures_taken(&self) -> bool {
        self.sender.pictures_taken()
    }

    /// Whether a source of pictures that keep coming (a capture, a stream) may leave this
    /// one, of `width` × `height`, unmade: nothing takes pictures
    /// ([`pictures_taken`](Output::pictures_taken)), no connection is still negotiating, and
    /// one of this size has been sent (the first always goes: what is made once for a size is
    /// then ready before a receiver comes). Asked for each picture, just before the work;
    /// counted in [`OutputStats::rested`]. [`send`](Output::send) does this by itself.
    pub fn picture_rests(&self, width: usize, height: usize) -> bool {
        let sent = *self.shared.size.lock_ok();
        let rests = sent == (width, height) && !self.sender.pictures_awaited();
        if rests {
            self.shared.rested.fetch_add(1, Ordering::Relaxed);
        }
        rests
    }

    /// Calls `f` with each picture and audio block this output sends, from now on, until
    /// the returned [`Tap`] is dropped: what a recorder or streaming gateway needs
    /// (`idn-ffmpeg`). `f` runs on the output's thread and must return at once (hand
    /// the frame to another thread).
    pub fn tap(&self, f: impl Fn(&TappedFrame) + Send + Sync + 'static) -> Tap {
        self.tap_by(None, false, f)
    }

    /// As [`tap`](Output::tap), wanting pictures only while `wanted` says so (a gateway
    /// with no recording or stream): meanwhile an application whose pictures are on the
    /// GPU may leave them there ([`samples_wanted`](Output::samples_wanted)). A picture
    /// left there doesn't reach this tap.
    pub fn tap_while(
        &self,
        wanted: impl Fn() -> bool + Send + Sync + 'static,
        f: impl Fn(&TappedFrame) + Send + Sync + 'static,
    ) -> Tap {
        self.tap_by(Some(Arc::new(wanted)), false, f)
    }

    pub(super) fn tap_by(
        &self,
        wanted: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        on_gpu: bool,
        f: impl Fn(&TappedFrame) + Send + Sync + 'static,
    ) -> Tap {
        let call: crate::sender::FrameTap = Arc::new(move |m: &Arc<MediaFrame>| {
            f(&TappedFrame {
                layout: m.fourcc,
                width: m.width,
                height: m.height,
                planes: m.planes.clone(),
                frame_rate: m.frame_rate,
                timecode: m.timecode,
                timestamp: m.timestamp,
                audio: m.audio.clone(),
                sample_rate: m.sample_rate,
                account: m.account,
                captions: m.captions.clone(),
                #[cfg(feature = "gpu")]
                gpu: m.gpu.clone(),
                precise: m.precise.clone(),
            })
        });
        #[cfg(feature = "gpu")]
        let id = match (wanted, on_gpu) {
            (Some(w), true) => self.sender.tap_gpu_while(w, call),
            (Some(w), false) => self.sender.tap_while(w, call),
            (None, true) => self.sender.tap_gpu(call),
            (None, false) => self.sender.tap(call),
        };
        #[cfg(not(feature = "gpu"))]
        let id = {
            let _ = on_gpu;
            match wanted {
                Some(w) => self.sender.tap_while(w, call),
                None => self.sender.tap(call),
            }
        };
        Tap {
            sender: self.sender.clone(),
            id,
        }
    }

    /// As [`send_planes`](Output::send_planes), `f`'s planes with their sizes and no
    /// samples: `fill` writes them straight into this machine's shared memory (§E.26),
    /// called once with each plane's place there (its rows packed, Y, Cb, Cr) before this
    /// returns; it says whether it wrote them. For use while only receivers reading that
    /// memory want samples ([`samples_wanted_off_ring`](Output::samples_wanted_off_ring)
    /// false): a receiver or tap of another kind gets no picture from this frame.
    pub fn send_planes_filled(
        &self,
        f: PlanarFrame,
        fill: &mut crate::machine::PlaneFill,
    ) -> Result<(), SendError> {
        self.send_planes_by(f, false, |m| self.sender.send_filled(m, fill))
    }

    /// The output's clock now, in 100 ns units: the timecode a frame or audio block
    /// handed over at this moment gets by default. Use it to stamp media that was
    /// captured earlier (subtract its age), so that audio and video meet on one timeline.
    ///
    /// The clock starts at the output's timestamp then (100 ns since 1970: site time
    /// while the machine's site clock is usable, else the system's clock) and runs on at
    /// the site's rate, never jumping or going back: outputs started while the site
    /// clock was usable, on any machine of the site, read the same time at the same
    /// moment while it stays usable (spec/extensions/idn-clock.md §C.3).
    pub fn timecode_now(&self) -> i64 {
        self.shared.clock.now()
    }

    /// Turns the alpha channel on or off from the next frame on (see
    /// [`OutputConfig::alpha`]). Connected receivers stay connected and simply get the
    /// new format.
    pub fn set_alpha(&self, alpha: bool) {
        self.shared.format.lock_ok().alpha = alpha;
    }

    /// Says whether the pictures of [`send_planes`](Self::send_planes) are interlaced, from
    /// the next one on (not at first): each a whole frame of two woven fields, the first on
    /// the even lines, at the output's frame rate (frames, not fields, a second). Receivers
    /// on the network then get the two fields, one after the other, as NDI sends them
    /// ([`VideoHeader::field_id`](crate::media::VideoHeader::field_id) 1 and 2), and stay
    /// connected (an [`Input`](crate::input::Input) puts them together again); taps, inputs of this process and receivers of compressed video get the
    /// whole frame. 4:2:0 pictures and those of [`send`](Self::send) go as progressive.
    pub fn set_interlaced(&self, interlaced: bool) {
        self.shared.format.lock_ok().interlaced = interlaced;
    }

    /// Changes the colours (matrix, transfer, primaries) the pictures are described with,
    /// from the next one on: for a source of ready planes ([`send_planes`](Self::send_planes))
    /// whose pictures come from files of different colours, one after another. Nothing is
    /// converted, and the RGBA of [`send`](Self::send) is still made Y'CbCr as
    /// [`OutputConfig::color`] says. Receivers stay connected. The range stays the one
    /// configured: receivers are told it once, as they connect.
    pub fn set_color(&self, color: &crate::color::ColorConfig) {
        let mut now = self.color.lock_ok();
        let new = crate::ext::ColorInfo::from_config(color);
        (now.matrix, now.transfer, now.primaries) = (new.matrix, new.transfer, new.primaries);
        self.sender.set_color_info(now.ndi_color_info());
    }

    /// Changes the bits a sample the pictures are described with
    /// ([`ColorInfo::bits`](crate::ext::ColorInfo::bits)), as [`set_color`](Self::set_color)
    /// does the colours. Receivers connected are told, those that connect later too. Never
    /// blocks.
    pub fn set_bits(&self, bits: u8) {
        self.color.lock_ok().bits = bits;
        self.sender.set_color_bits(bits);
    }

    /// Changes the frame rate the stream is labelled with, from the next frame on (see
    /// [`OutputConfig::frame_rate`]). Receivers stay connected. A zero numerator or
    /// denominator is ignored.
    pub fn set_frame_rate(&self, frame_rate: (u32, u32)) {
        if frame_rate.0 > 0 && frame_rate.1 > 0 {
            self.shared.format.lock_ok().frame_rate = frame_rate;
        }
    }

    /// The TCP port receivers connect to (useful with `port: 0`, and for manual
    /// `ip:port` entry on the receiving side).
    pub fn port(&self) -> u16 {
        self.sender.port()
    }

    /// Whether inputs of this process opened with [`InputConfig::local`] take this
    /// output's frames as they are (the default) or receive it over the network like any
    /// other. Off for an output whose own compressed pictures are cheaper to receive than
    /// its samples: a file passing its pictures through needs no decode of its own then.
    /// Inputs already open keep their way.
    ///
    /// [`InputConfig::local`]: crate::input::InputConfig::local
    pub fn set_local_inputs(&self, on: bool) {
        if on {
            crate::local::register(&self.sender);
        } else {
            crate::local::unregister(self.sender.port());
        }
    }

    /// Receivers currently connected and receiving.
    pub fn receivers(&self) -> usize {
        self.sender.receivers()
    }

    /// Of [`receivers`](Self::receivers), those that need 4:2:2 pictures: they didn't say
    /// they take 4:2:0 (`x_idn_420`, §E.16.4; NDI receivers, and IDN inputs with
    /// [`InputConfig::accept_420`](crate::input::InputConfig::accept_420) off). While it
    /// is 0, an application whose pictures are 4:2:0 may send them so
    /// ([`PlanarFrame::layout`] SHQ0) without making 4:2:2 for anyone.
    pub fn receivers_needing_422(&self) -> usize {
        self.sender.receivers_needing_422()
    }

    /// Health reports from connected IDN receivers, by receiver name: frames received,
    /// lost and late, decode time and transport. Updated about once a second. NDI
    /// receivers don't report.
    pub fn receiver_reports(&self) -> Vec<(String, crate::ext::ReceiverReport)> {
        self.sender.receiver_reports()
    }

    /// Asks connected receivers to identify themselves for `seconds` (1 to 60), with three
    /// short beeps on their outputs if `tone` (only receivers that play sound beep): the
    /// one named `receiver` (as [`Output::receiver_reports`] names it), or every one.
    /// Only IDN receivers that take it (`identify/1`, [`Identify`](crate::ext::Identify)),
    /// and only with [`OutputConfig::identify`] on; never blocks (the requests go out on
    /// the output's own thread, at most 16 waiting: more are dropped); returns how many
    /// receivers it was queued for (0 when dropped).
    pub fn identify_receivers(&self, receiver: Option<&str>, seconds: u32, tone: bool) -> usize {
        self.sender
            .identify_receivers(receiver, crate::ext::Identify::new(seconds, tone))
    }

    /// Receivers' requests that this output identify itself, since the last call, oldest
    /// first, as (receiver name, request): the latest from each receiver, at most 16. The
    /// application shows where the source is (a lamp, its screen), and beeps only if it
    /// plays sound. Only with [`OutputConfig::identify`] on.
    pub fn take_identify(&self) -> Vec<(String, crate::ext::Identify)> {
        self.sender.take_identify()
    }

    /// The receivers [`receivers`](Self::receivers) counts: each one's name, what it is
    /// and how media reaches it, from its health reports. A receiver that hasn't reported
    /// yet (about the first second, and NDI receivers always) is listed as `other` with no
    /// transport.
    pub fn listeners(&self) -> Vec<Listener> {
        self.sender
            .listeners()
            .into_iter()
            .map(|(name, r)| {
                let (kind, transport) =
                    r.map_or((String::new(), String::new()), |r| (r.kind, r.transport));
                Listener {
                    name,
                    kind: if kind.is_empty() {
                        "other".into()
                    } else {
                        kind
                    },
                    transport,
                }
            })
            .collect()
    }

    /// Withdraws the output and tells receivers why. With
    /// [`Departure::Restart`](crate::ext::Departure::Restart), IDN receivers keep retrying
    /// quickly and reconnect within about a second of the output reappearing.
    pub fn close(self, why: crate::ext::Departure) {
        self.sender.depart(why);
        // Drop does the rest; the departure has already been announced.
    }

    /// Counters since the output was created.
    pub fn stats(&self) -> OutputStats {
        let st = self.sender.status();
        OutputStats {
            submitted: self.shared.submitted.load(Ordering::Relaxed),
            replaced: self.shared.replaced.load(Ordering::Relaxed),
            repeated: self.shared.repeated.load(Ordering::Relaxed),
            rested: self.shared.rested.load(Ordering::Relaxed),
            mc_key_changes: self.sender.mc_keys().map_or(0, |k| k.0),
            mc_receivers: self.sender.mc_keys().map_or(0, |k| k.1),
            mc_resent: self.sender.mc_resent(),
            codec_encoded: self.sender.codec_counts().1,
            codec_passed: self.sender.codec_counts().0,
            machine_readers: st.machine_readers,
            gpu_readers: st.gpu_readers,
            shq_encodes: st.shq_encodes,
            codec_encoders: st.codec_encoders,
        }
    }
}
