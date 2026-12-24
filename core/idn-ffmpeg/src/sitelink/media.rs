//! Sources over the link: subscribing, sending one, receiving the far side's.

use super::*;
use idn_open_protocol::api::AudioOptions;

/// What the far end asks of a source being sent: a keyframe, what its receivers send the
/// source, and what it wants the source as.
pub(super) struct Asked<'a> {
    pub keyframe: &'a AtomicBool,
    pub back: &'a Mutex<Vec<Back>>,
    pub want: &'a Mutex<(Ask, bool)>,
}

/// The picture rate said of a source sent with one picture in `every`.
pub(super) fn thinned(fps: (u32, u32), every: Option<u32>) -> (u32, u32) {
    match every {
        Some(n) => (fps.0, fps.1.saturating_mul(n)),
        None => fps,
    }
}

/// The answer to a `want`: what `source` is sent as; `fixed`: it crosses as it came, and
/// nothing of the wish is done.
pub(super) fn serving(source: &str, ask: Ask, fixed: bool) -> Value {
    let (size, every) = if fixed { (None, None) } else { ask };
    json!({"t": "serving", "source": source, "size": size, "every": every, "fixed": fixed})
}

/// A decoder that couldn't be opened, for what (`K`: a codec, a configuration): tried
/// again only after [`REFUSED_RETRY`], not for each packet; another `K` at once.
#[derive(Debug)]
pub(super) struct NoDecoder<K>(Option<(K, Instant)>);

impl<K> Default for NoDecoder<K> {
    fn default() -> Self {
        NoDecoder(None)
    }
}

impl<K: PartialEq> NoDecoder<K> {
    /// Whether `k`'s decoder isn't to be tried yet.
    pub fn waits(&self, k: &K, now: Instant) -> bool {
        self.0
            .as_ref()
            .is_some_and(|(f, at)| f == k && now.saturating_duration_since(*at) < REFUSED_RETRY)
    }

    /// `k`'s couldn't be opened; whether for the first time.
    pub fn failed(&mut self, k: K, now: Instant) -> bool {
        let first = self.0.as_ref().is_none_or(|(f, _)| *f != k);
        self.0 = Some((k, now));
        first
    }

    /// One was opened; whether one couldn't be before.
    pub fn opened(&mut self) -> bool {
        self.0.take().is_some()
    }
}

impl Session {
    /// A far source that can't be decoded here: said to the far side and in the status,
    /// and logged when it is the `first` time.
    fn cant_decode(&self, source: &str, why: String, first: bool) {
        if first {
            log(&format!("{source}: {why}"));
        }
        self.refusals.lock_ok().said(source, &why, Instant::now());
        self.send_ctl(json!({"t": "refused", "source": source, "why": why, "cant_decode": true}));
    }

    pub(super) fn subscribe(self: &Arc<Self>, source: &str) {
        let refuse =
            |why: String| self.send_ctl(json!({"t": "refused", "source": source, "why": why}));
        // Received from where the catalogue found it: its Discovery Server, or mDNS.
        let Some(server) = self
            .catalogue
            .lock_ok()
            .get(source)
            .map(|l| l.server.clone())
        else {
            return refuse("not a source that crosses this link".into());
        };
        let mut subs = self.subs.lock_ok();
        if subs.contains_key(source) {
            return;
        }
        let used = self.reserved(&subs);
        if used + FIRST_RESERVE.min(MIN_VIDEO * 2) > self.limit() {
            drop(subs);
            return refuse(if used == 0 {
                format!(
                    "the link's limit ({:.0} Mbit/s) is below one stream's",
                    self.settings.limit_mbps
                )
            } else {
                format!(
                    "the link is full ({:.0} of {:.0} Mbit/s in use)",
                    used as f64 / 1e6,
                    self.settings.limit_mbps
                )
            });
        }
        let sub = Sub {
            stop: Default::default(),
            reserved: Arc::new(AtomicU64::new(FIRST_RESERVE.min(self.limit() - used))),
            keyframe: Default::default(),
            back: Default::default(),
            want: Default::default(),
        };
        let (stop, reserved, keyframe, back, want) = (
            sub.stop.clone(),
            sub.reserved.clone(),
            sub.keyframe.clone(),
            sub.back.clone(),
            sub.want.clone(),
        );
        subs.insert(source.to_owned(), sub);
        drop(subs);
        let me = self.clone();
        let name = source.to_owned();
        std::thread::Builder::new()
            .name("idn-site-send".into())
            .spawn(move || {
                let asked = Asked {
                    keyframe: &keyframe,
                    back: &back,
                    want: &want,
                };
                if let Err(e) = me.send_source(&name, server, &stop, &reserved, asked)
                    && !stop.load(Ordering::Relaxed)
                {
                    log(&format!("{name}: {e}"));
                    me.send_ctl(json!({"t": "refused", "source": name, "why": e.to_string()}));
                }
                let mut subs = me.subs.lock_ok();
                if subs.get(&name).is_some_and(|s| Arc::ptr_eq(&s.stop, &stop)) {
                    subs.remove(&name);
                }
            })
            .expect("thread");
    }

    /// Receives `name` here, looked up on `server` (`None`: mDNS) as the catalogue found
    /// it, and sends it across until told to stop.
    pub(super) fn send_source(
        &self,
        name: &str,
        server: Option<String>,
        stop: &AtomicBool,
        reserved: &AtomicU64,
        asked: Asked<'_>,
    ) -> io::Result<()> {
        let Asked {
            keyframe,
            back,
            want,
        } = asked;
        // `None` is mDNS: the Input puts the Node's Discovery Server in its place, but a
        // link end looks on mDNS only when its Node has none (`idn link` takes the Node's).
        let input = Input::open(InputConfig {
            discovery_server: server,
            secure: Some(self.settings.secure.clone()),
            receiver_name: "site link".into(),
            queue: 4,
            ..InputConfig::new(name)
        })?;
        let header = |kind: &str| json!({"source": name, "kind": kind}).to_string();
        let (mut video, mut audio): (Option<SiteSend>, Option<SiteSend>) = (None, None);
        let open = |slot: &mut Option<SiteSend>, kind: &str| -> io::Result<()> {
            if slot.is_none() {
                let mut s = self.conn.open_uni()?;
                s.send(header(kind).as_bytes())?;
                *slot = Some(s);
            }
            Ok(())
        };
        let mut enc =
            crate::live::LiveEncoder::new(self.settings.codec, &format!("site link: {name}"));
        let (mut enc_scale, mut period) = (100u32, Duration::from_millis(33));
        let mut aac: Option<(Vec<u8>, Box<dyn idn_open_protocol::codec::AudioDecoder>)> = None;
        // Sound as Opus once the link is tight (X.12.8); kept from then on, so it doesn't
        // switch back and forth.
        let mut opus: Option<crate::opus::OpusEncoder> = None;
        // What crosses without the link's encoder (sound, NDI|HX as it came, metadata),
        // bytes: a source the encoder never opens for reserves what it really sends.
        let carried = std::cell::Cell::new(0u64);
        let carry = |s: &mut SiteSend, m: &[u8]| -> io::Result<()> {
            carried.set(carried.get() + 4 + m.len() as u64);
            s.send(m)
        };
        let mut sound =
            |audio: &mut Option<SiteSend>, rate: u32, ch: &[Vec<f32>]| -> io::Result<()> {
                let fits = rate == 48_000 && ch.len() == 2 && self.far_opus.load(Ordering::Relaxed);
                let tight = match self.settings.sound {
                    SoundCoding::Pcm => false,
                    SoundCoding::Opus => true,
                    SoundCoding::Auto => {
                        self.settings.limit_mbps < TIGHT_MBPS
                            || self.scale.load(Ordering::Relaxed) < 100
                    }
                };
                if fits && (opus.is_some() || tight) {
                    if opus.is_none() {
                        opus = Some(crate::opus::OpusEncoder::open()?);
                        log(&format!("{name}: sound as Opus"));
                    }
                    for p in opus.as_mut().unwrap().push(ch)? {
                        carry(audio.as_mut().unwrap(), &opus_message(&p))?;
                    }
                    return Ok(());
                }
                carry(audio.as_mut().unwrap(), &audio_message(rate, ch))
            };
        // Codec errors in a row: each costs a packet; too many end the link (the video's
        // are the live encoder's).
        let mut audio_failures = crate::failures::FailureRun::default();
        let started = Instant::now();
        // The encoder opened (its bit rate reserved), and since when `carried` counts.
        let (mut fitted, mut window) = (false, Instant::now());
        // The encoder's share, and what is sent beside it (sound) as last measured: both
        // reserved (the sound was left out once the encoder opened).
        let (mut video_res, mut beside) = (0u64, 0u64);
        // What the far end wants the source as, its answer owed, and whether the source
        // crosses as it came (known from its first picture): such a one can't be made
        // smaller or thinned.
        let (mut ask, mut owed, mut fixed): (Ask, bool, Option<bool>) = ((None, None), false, None);
        // Pictures since one in N was asked for: the first of each N is sent.
        let mut nth = 0u32;
        while !stop.load(Ordering::Relaxed) && !self.stop.load(Ordering::Relaxed) {
            // The far end's wish taken up: the source asked for the size (an IDN source
            // then sends no more; another is scaled down here), the pictures thinned
            // here.
            let new = {
                let mut w = want.lock_ok();
                std::mem::take(&mut w.1).then_some(w.0)
            };
            if let Some(new) = new {
                input.set_max_size(new.0);
                enc.set_max(new.0.map(|(w, h)| (w as usize, h as usize)));
                if new.1 != ask.1 {
                    // (The encoder opened again at the new picture rate.)
                    nth = 0;
                    enc.reopen();
                }
                (ask, owed) = (new, true);
            }
            if let (true, Some(fixed)) = (owed, fixed) {
                owed = false;
                self.send_ctl(serving(name, ask, fixed));
            }
            // What the far receivers send the source (tally lights, PTZ).
            for b in std::mem::take(&mut *back.lock_ok()) {
                match b {
                    Back::Tally(program, preview) => input.set_tally(program, preview),
                    Back::Meta(xml) => input.send_metadata(&xml),
                }
            }
            // A source the encoder never opened for (sound alone, NDI|HX): reserved what
            // it sends (it kept the first reservation for good); one it
            // opened for, its share and its sound.
            if window.elapsed() >= RESERVE_EVERY {
                let (bytes, dt) = (carried.take(), window.elapsed());
                beside = super::rate::beside_reserve(bytes, dt);
                let r = if fitted {
                    video_res + beside
                } else {
                    super::rate::carried_reserve(bytes, dt)
                };
                reserved.store(r, Ordering::Relaxed);
                window = Instant::now();
            }
            let Some(ev) = input.recv(Duration::from_millis(200)) else {
                continue;
            };
            match ev {
                InputEvent::Video(v) => {
                    // A picture already late is dropped, not queued behind (X.12.4).
                    if v.received.elapsed() > Duration::from_millis(250) {
                        continue;
                    }
                    if fixed != Some(false) {
                        (fixed, owed) = (Some(false), owed || ask != (None, None));
                    }
                    // One in N wanted: the others dropped before the encoder.
                    if let Some(n) = ask.1 {
                        let keep = nth.is_multiple_of(n);
                        nth = (nth + 1) % n;
                        if !keep {
                            v.picture.recycle();
                            continue;
                        }
                    }
                    let p = &v.picture;
                    let size = enc.size_of(p.width, p.height);
                    let said = thinned((v.header.frame_rate_n, v.header.frame_rate_d), ask.1);
                    let fps = (said.0.max(1), said.1.max(1));
                    // Opened again at a rate 10 points off the link's.
                    let scale = self.scale.load(Ordering::Relaxed);
                    if scale.abs_diff(enc_scale) >= 10 {
                        enc.reopen();
                    }
                    let pts = started.elapsed().as_nanos() as i64 / 100;
                    let force = keyframe.swap(false, Ordering::Relaxed);
                    let pic = crate::live::LivePicture {
                        planes: &p.planes,
                        layout: p.fourcc,
                        width: p.width,
                        height: p.height,
                        fps,
                        color: v.rgb,
                    };
                    // The link's share for this source, scaled by how the link is doing,
                    // at least a floor by the picture's size.
                    let out = enc.encode(
                        &self.ff,
                        &pic,
                        |(w, h)| {
                            fitted = true;
                            enc_scale = scale;
                            period = Duration::from_secs_f64(fps.1 as f64 / fps.0 as f64);
                            let full = self.fit(w, h, reserved, beside);
                            video_res = full;
                            (full * scale as u64 / 100).max(bitrate_for(1.0, w, h, MIN_BITRATE))
                        },
                        pts,
                        force,
                    )?;
                    // Its memory back to the decoder for the next picture.
                    v.picture.recycle();
                    let Some(out) = out else { continue };
                    for e in out {
                        open(&mut video, "video")?;
                        let fps = said;
                        let t = Instant::now();
                        video.as_mut().unwrap().send(&video_message(
                            self.settings.codec,
                            e.keyframe,
                            size,
                            fps,
                            pts,
                            &e.extra,
                            &e.data,
                        ))?;
                        if t.elapsed() > period / 2 {
                            self.blocked.store(true, Ordering::Relaxed);
                        }
                    }
                }
                // NDI|HX: as it came.
                InputEvent::Compressed(c) => {
                    if fixed != Some(true) {
                        (fixed, owed) = (Some(true), owed || ask != (None, None));
                    }
                    open(&mut video, "video")?;
                    let h = &c.header;
                    let size = (h.width as usize, h.height as usize);
                    carry(
                        video.as_mut().unwrap(),
                        &video_message(
                            c.codec,
                            c.keyframe,
                            size,
                            (h.frame_rate_n, h.frame_rate_d),
                            c.pts,
                            &c.extra,
                            &c.data,
                        ),
                    )?;
                }
                InputEvent::Audio(a) => {
                    open(&mut audio, "audio")?;
                    sound(&mut audio, a.header.sample_rate, &a.channels)?;
                }
                // The far side takes AAC as it came: sent so (no decode, no re-encode).
                InputEvent::CompressedAudio(c) if self.far_aac.load(Ordering::Relaxed) => {
                    open(&mut audio, "audio")?;
                    carry(
                        audio.as_mut().unwrap(),
                        &aac_message(&idn_open_protocol::codec::CodedAudio {
                            data: c.data.clone(),
                            config: c.config.clone(),
                            samples: c.header.samples,
                            channels: c.header.channels,
                            sample_rate: c.header.sample_rate,
                        }),
                    )?;
                }
                InputEvent::CompressedAudio(c) => {
                    if aac.as_ref().is_none_or(|a| a.0 != c.config) {
                        match self.ff.open_aac(&c.config) {
                            Ok(d) => aac = Some((c.config.clone(), d)),
                            Err(e) => {
                                if audio_failures.failed(&e)? {
                                    log(&format!("{name}: opening the AAC decoder: {e}"));
                                }
                                continue;
                            }
                        }
                    }
                    // A packet the decoder refuses: dropped, the decoder opened again for
                    // the next (the link goes on).
                    let channels = match aac.as_mut().unwrap().1.decode(&c.data) {
                        Ok(ch) => {
                            audio_failures.ok();
                            ch
                        }
                        Err(e) => {
                            if audio_failures.failed(&e)? {
                                log(&format!("{name}: AAC decode: {e}"));
                            }
                            aac = None;
                            continue;
                        }
                    };
                    if !channels.is_empty() {
                        open(&mut audio, "audio")?;
                        sound(&mut audio, c.header.sample_rate, &channels)?;
                    }
                }
                InputEvent::Metadata { kind: 3, xml } => {
                    open(&mut video, "video")?;
                    carry(video.as_mut().unwrap(), &meta_message(&xml))?;
                }
                InputEvent::State(ConnectionState::Lost(why)) => log(&format!("{name}: {why}")),
                _ => {}
            }
        }
        for s in [video, audio].iter_mut().flatten() {
            s.finish();
        }
        Ok(())
    }

    /// A stream from the far side: one source's video or sound, offered here.
    pub(super) fn receive(&self, mut r: idn_open_protocol::link::SiteRecv) {
        let Ok(Some(h)) = r.recv() else { return };
        let Ok(h) = serde_json::from_slice::<Value>(&h) else {
            return;
        };
        let name = h["source"].as_str().unwrap_or_default().to_owned();
        let Some((output, receiving)) = self
            .offers
            .lock_ok()
            .get(&name)
            .map(|o| (o.output.clone(), o.receiving.clone()))
        else {
            return;
        };
        receiving.store(true, Ordering::Relaxed);
        let mut dec: Option<(Codec, Box<dyn VideoDecoder>)> = None;
        let mut waiting_key = true;
        let mut coded = crate::coded::CodedByPts::<CodedPicture>::new(8);
        let mut rate = (0u32, 0u32);
        let mut opus: Option<crate::opus::OpusDecoder> = None;
        let (mut no_video, mut no_opus, mut no_aac) = (
            NoDecoder::<Codec>::default(),
            NoDecoder::<()>::default(),
            NoDecoder::<Vec<u8>>::default(),
        );
        // Sound packets the decoder refuses.
        let mut bad = idn_open_protocol::log::Throttle::new(DECODE_LOG_EVERY);
        // AAC as the source sent it: decoded here for receivers that take samples, and
        // sent on as it came to those that take AAC.
        let mut aac: Option<(Vec<u8>, Box<dyn idn_open_protocol::codec::AudioDecoder>)> = None;
        while let Ok(Some(m)) = r.recv() {
            self.received
                .fetch_add(m.len() as u64 + 4, Ordering::Relaxed);
            match m.first() {
                Some(b'V') => {
                    let Some(v) = parse_video(&m) else { continue };
                    if v.fps != rate && v.fps.0 > 0 && v.fps.1 > 0 {
                        rate = v.fps;
                        output.set_frame_rate(rate);
                    }
                    if dec.as_ref().is_none_or(|d| d.0 != v.codec) {
                        let now = Instant::now();
                        if no_video.waits(&v.codec, now) {
                            continue;
                        }
                        match DecoderFactory::open(&*self.ff, v.codec) {
                            Ok(d) => dec = Some((v.codec, d)),
                            Err(e) => {
                                let why = format!("no {} decoder here: {e}", v.codec.name());
                                self.cant_decode(&name, why, no_video.failed(v.codec, now));
                                continue;
                            }
                        }
                        if no_video.opened() {
                            self.refusals.lock_ok().over(&name);
                            // (In the middle of a group: not left to wait for its end.)
                            if !v.keyframe {
                                self.send_ctl(json!({"t": "keyframe", "source": name}));
                            }
                        }
                        waiting_key = true;
                    }
                    if waiting_key && !v.keyframe {
                        continue;
                    }
                    waiting_key = false;
                    coded.push(
                        v.pts,
                        CodedPicture {
                            codec: v.codec,
                            keyframe: v.keyframe,
                            data: v.data.to_vec(),
                            extra: v.extra.to_vec(),
                        },
                    );
                    let d = dec.as_mut().unwrap();
                    let mut out = match d.1.decode(v.data, v.keyframe, v.pts) {
                        Ok(p) => p,
                        Err(e) => {
                            log(&format!("{name}: {e}; asking for a keyframe"));
                            waiting_key = true;
                            self.send_ctl(json!({"t": "keyframe", "source": name}));
                            continue;
                        }
                    };
                    while let Some(p) = out {
                        let pts = p.pts.unwrap_or(v.pts);
                        let c = coded.take(pts);
                        let _ = output.send_planes(PlanarFrame {
                            layout: idn_open_protocol::shq::Fourcc::Shq0,
                            width: p.width,
                            height: p.height,
                            planes: Arc::new(p.planes),
                            timestamp: None,
                            timecode: None,
                            audio: None,
                            coded: c,
                        });
                        out = d.1.poll().ok().flatten();
                    }
                }
                Some(b'A') => {
                    if let Some(block) = parse_audio(&m) {
                        let _ = output.send_audio(block, AudioOptions::default());
                    }
                }
                // One Opus packet: 20 ms of stereo 48 kHz sound (X.12.8).
                Some(b'O') => {
                    if opus.is_none() {
                        let now = Instant::now();
                        if no_opus.waits(&(), now) {
                            continue;
                        }
                        match crate::opus::decoder() {
                            Ok(d) => opus = Some(d),
                            Err(e) => {
                                let why = format!("no Opus decoder here: {e}");
                                self.cant_decode(&name, why, no_opus.failed((), now));
                                continue;
                            }
                        }
                        if no_opus.opened() {
                            self.refusals.lock_ok().over(&name);
                        }
                    }
                    match opus.as_mut().unwrap().decode(&m[1..]) {
                        Ok(ch) if !ch.is_empty() => {
                            let _ = output
                                .send_audio(AudioBlock::new(48_000, ch), AudioOptions::default());
                        }
                        Ok(_) => {}
                        Err(e) => {
                            bad.log(&format!("site link: {name}: Opus: {e}"), "packets refused");
                        }
                    }
                }
                Some(b'C') => {
                    let Some(c) = parse_aac(&m) else { continue };
                    if aac.as_ref().is_none_or(|a| a.0 != c.config) {
                        let now = Instant::now();
                        if no_aac.waits(&c.config, now) {
                            continue;
                        }
                        match self.ff.open_aac(&c.config) {
                            Ok(d) => aac = Some((c.config.clone(), d)),
                            Err(e) => {
                                let why = format!("no AAC decoder here: {e}");
                                let first = no_aac.failed(c.config.clone(), now);
                                self.cant_decode(&name, why, first);
                                continue;
                            }
                        }
                        if no_aac.opened() {
                            self.refusals.lock_ok().over(&name);
                        }
                    }
                    match aac.as_mut().unwrap().1.decode(&c.data) {
                        Ok(ch) if !ch.is_empty() => {
                            let block = AudioBlock::new(c.sample_rate, ch);
                            let _ = output.send_audio(
                                block,
                                AudioOptions {
                                    coded: Some(c),
                                    ..Default::default()
                                },
                            );
                        }
                        Ok(_) => {}
                        Err(e) => {
                            bad.log(&format!("site link: {name}: AAC: {e}"), "packets refused");
                            aac = None;
                        }
                    }
                }
                Some(b'M') => {
                    let _ = output.send_metadata(&String::from_utf8_lossy(&m[1..]));
                }
                _ => {}
            }
        }
        receiving.store(false, Ordering::Relaxed);
    }
}
