//! Sources over the link: subscribing, sending one, receiving the far side's.

use super::choice::{Takes, Wanted, is_deep, own_colours};
use super::times::{At, PacketTimes, Placed, SoundCount};
use super::video::{FarVideo, Said};
use super::*;
use crate::coded::CodedByPts;
use crate::failures::FailureRun;
use idn_open_protocol::codec::{AacError, AacIn, Decoded};
use idn_open_protocol::shq::{Fourcc, Plane16};

/// What the far end asks of a source being sent: a keyframe, what its receivers send the
/// source, and what it wants the source as.
pub(super) struct Asked<'a> {
    pub keyframe: &'a AtomicBool,
    pub back: &'a Mutex<Waiting>,
    pub want: &'a Mutex<Wanted>,
}

/// A source being sent, as its two threads share it: one has its sound, the other its
/// pictures and all else, so that no block waits for a picture to be encoded or sent.
#[derive(Clone, Copy)]
struct Sending<'a> {
    name: &'a str,
    /// Connected to again by the pictures' thread, for more than 8 bits.
    input: &'a Mutex<Arc<Input>>,
    /// The subscription's end.
    stop: &'a AtomicBool,
    /// One of the two has ended: the other does.
    over: &'a AtomicBool,
    /// Bytes that crossed without the link's encoder (sound, NDI|HX as it came, metadata): a
    /// source the encoder never opens for reserves what it really sends.
    carried: &'a AtomicU64,
}

/// What one thread has replaced while another may still use it. Letting go of the last of it
/// may wait for its threads: the one that replaced it does that, never the other.
pub(super) struct Replaced<T>(Option<Arc<T>>);

impl<T> Default for Replaced<T> {
    fn default() -> Self {
        Replaced(None)
    }
}

impl<T> Replaced<T> {
    /// Keeps `old` until no other has it.
    pub fn keep(&mut self, old: Arc<T>) {
        self.0 = Some(old);
    }

    /// Lets go of it here once no other has it; whether nothing is kept any more.
    pub fn let_go(&mut self) -> bool {
        self.0 = self.0.take().and_then(|old| Arc::try_unwrap(old).err());
        self.0.is_none()
    }
}

/// Says that a thread of a [`Sending`] is over, however it ends.
struct Over<'a>(&'a AtomicBool);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Sending<'_> {
    /// Sends `m`, which crosses without the link's encoder.
    fn carry(&self, to: &mut SiteSend, m: &[u8]) -> io::Result<()> {
        self.carried
            .fetch_add(4 + m.len() as u64, Ordering::Relaxed);
        to.send(m)
    }
}

/// `message` as a far side gets it that takes the source's times (`takes`), if there is one,
/// or doesn't.
pub(super) fn with_time(takes: bool, time: Option<SourceTime>, message: Vec<u8>) -> Vec<u8> {
    match time.filter(|_| takes) {
        Some(t) => timed_message(t, &message),
        None => message,
    }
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

/// A far source's decoded picture as it is offered here, `coded` beside it, and its 16-bit
/// planes where it has more than 8 bits: then in its own colours.
pub(super) fn shown(
    p: Decoded,
    coded: Option<CodedPicture>,
) -> (PlanarFrame, Option<Arc<Vec<Plane16>>>) {
    let deep = p.precise.is_some();
    // (The chroma of more than 8 bits comes as the video has it.)
    let full_rows = deep && p.planes.get(1).is_some_and(|c| c.height == p.height);
    let color = own_colours(crate::decode::colours(&p)).filter(|_| deep);
    let frame = PlanarFrame {
        layout: if full_rows {
            Fourcc::Shq2
        } else {
            Fourcc::Shq0
        },
        width: p.width,
        height: p.height,
        planes: Arc::new(p.planes),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded,
        color,
    };
    (frame, p.precise.map(Arc::new))
}

/// Gives a picture the time `placed` (none: it is sent as it comes). The timecode too, which
/// the sound's goes with ([`SoundCount`]). A time that isn't site time is sent without the site
/// clock's mark (`own_clock`), as the sound's is.
pub(super) fn dated(frame: &mut PlanarFrame, placed: Option<Placed>) {
    let stamp = placed.map(|p| p.stamp);
    (frame.timestamp, frame.timecode) = (stamp, stamp);
    frame.own_clock = placed.is_some_and(|p| !p.site);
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
        // Asked for again while it is still sent: the far end has let go of what came (the
        // source went away there for a moment) and waits for a new stream. (Left as it was,
        // it got nothing, and no word of it.)
        if let Some(old) = subs.remove(source) {
            old.stop.store(true, Ordering::Relaxed);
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

    /// Whether a source being sent goes on.
    fn sending(&self, s: &Sending<'_>) -> bool {
        ![s.stop, s.over, &self.stop]
            .iter()
            .any(|f| f.load(Ordering::Relaxed))
    }

    /// The stream in `slot` for `source`'s `kind`, opened with the first message for it.
    fn stream<'a>(
        &self,
        slot: &'a mut Option<SiteSend>,
        source: &str,
        kind: &str,
    ) -> io::Result<&'a mut SiteSend> {
        if slot.is_none() {
            let mut s = self.conn.open_uni()?;
            s.send(
                json!({"source": source, "kind": kind})
                    .to_string()
                    .as_bytes(),
            )?;
            *slot = Some(s);
        }
        Ok(slot.as_mut().expect("opened above"))
    }

    /// `message` with the time its source gave it, where the far side takes that.
    fn timed(&self, time: Option<SourceTime>, message: Vec<u8>) -> Vec<u8> {
        with_time(self.far_times.load(Ordering::Relaxed), time, message)
    }

    /// Receives `name` here, looked up on `server` (`None`: mDNS) as the catalogue found
    /// it, and sends it across until told to stop: its sound from a thread of its own.
    pub(super) fn send_source(
        &self,
        name: &str,
        server: Option<String>,
        stop: &AtomicBool,
        reserved: &AtomicU64,
        asked: Asked<'_>,
    ) -> io::Result<()> {
        // `None` is mDNS: the Input puts the Node's Discovery Server in its place, but a
        // link end looks on mDNS only when its Node has none (`idn link` takes the Node's).
        // (`precise`: with more than 8 bits. Asked for once the source turns out to have
        // them and they can cross: decoding them costs more.)
        let from = |precise: bool| {
            Input::open(InputConfig {
                discovery_server: server.clone(),
                // (Where the catalogue found it, and nowhere else: another source of its name
                // on this network isn't the one the far side asked for.)
                mdns_fallback: false.into(),
                secure: Some(self.settings.secure.clone()),
                receiver_name: "site link".into(),
                queue: 4,
                precise,
                ..InputConfig::new(name)
            })
        };
        let input = Mutex::new(Arc::new(from(false)?));
        let (over, carried) = (AtomicBool::new(false), AtomicU64::new(0));
        // (Here, so that it outlives the sound's thread.)
        let mut replaced = Replaced::default();
        let sending = Sending {
            name,
            input: &input,
            stop,
            over: &over,
            carried: &carried,
        };
        std::thread::scope(|threads| {
            let sound = std::thread::Builder::new()
                .name("idn-site-sound".into())
                .spawn_scoped(threads, || {
                    let _over = Over(&over);
                    self.send_sound(sending)
                })?;
            let pictures = {
                let _over = Over(&over);
                self.send_pictures(sending, &from, &mut replaced, reserved, asked)
            };
            let sound = sound
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("sending its sound failed")));
            pictures.and(sound)
        })
    }

    /// The sound of a source being sent, until that ends.
    fn send_sound(&self, sending: Sending<'_>) -> io::Result<()> {
        let name = sending.name;
        let mut out: Option<SiteSend> = None;
        let mut aac = AacIn::default();
        // Sound as Opus once the link is tight (§N.14.2); kept from then on, so it doesn't
        // switch back and forth.
        let mut opus: Option<crate::opus::OpusEncoder> = None;
        let mut packets = PacketTimes::default();
        let mut sound = |out: &mut SiteSend,
                         rate: u32,
                         ch: &[Vec<f32>],
                         time: Option<SourceTime>|
         -> io::Result<()> {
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
                packets.fed(time, ch[0].len().min(ch[1].len()));
                let coded = opus.as_mut().unwrap().push(ch)?;
                for (t, p) in packets.of(coded.len()).into_iter().zip(&coded) {
                    sending.carry(out, &self.timed(t, opus_message(p)))?;
                }
                return Ok(());
            }
            sending.carry(out, &self.timed(time, audio_message(rate, ch)))
        };
        // Codec errors in a row: each costs a packet; too many end the link (the video's
        // are the live encoder's).
        let mut failures = FailureRun::default();
        while self.sending(&sending) {
            let input = sending.input.lock_ok().clone();
            match input.recv_sound(Duration::from_millis(200)) {
                Some(InputEvent::Audio(a)) => {
                    let h = &a.header;
                    let time = SourceTime::of(h.timestamp, h.metadata.as_deref());
                    let out = self.stream(&mut out, name, "audio")?;
                    sound(out, h.sample_rate, &a.channels, time)?;
                }
                Some(InputEvent::CompressedAudio(c)) => {
                    let h = &c.header;
                    let time = SourceTime::of(h.timestamp, h.metadata.as_deref());
                    // The far side takes AAC as it came: sent so (no decode, no re-encode).
                    if self.far_aac.load(Ordering::Relaxed) {
                        let m = aac_message(&idn_open_protocol::codec::CodedAudio {
                            data: c.data,
                            config: c.config,
                            samples: h.samples,
                            channels: h.channels,
                            sample_rate: h.sample_rate,
                        });
                        let out = self.stream(&mut out, name, "audio")?;
                        sending.carry(out, &self.timed(time, m))?;
                        continue;
                    }
                    // A packet the decoder refuses is dropped, the decoder opened again for
                    // the next (the link goes on).
                    let channels = match aac.decode(&c.config, &c.data, |x| self.ff.open_aac(x)) {
                        Ok(ch) => {
                            failures.ok();
                            ch
                        }
                        Err(e) => {
                            let (what, e) = match e {
                                AacError::Open(e) => ("opening the AAC decoder", e),
                                AacError::Decode(e) => ("AAC decode", e),
                            };
                            if failures.failed(&e)? {
                                log(&format!("{name}: {what}: {e}"));
                            }
                            continue;
                        }
                    };
                    if !channels.is_empty() {
                        let out = self.stream(&mut out, name, "audio")?;
                        sound(out, h.sample_rate, &channels, time)?;
                    }
                }
                _ => {}
            }
        }
        if let Some(s) = &mut out {
            s.finish();
        }
        Ok(())
    }

    /// The pictures and metadata of a source being sent, and what the far side asks of it,
    /// until that ends. `from` connects to the source (`true`: with more than 8 bits);
    /// `replaced` keeps the input that was connected before.
    fn send_pictures(
        &self,
        sending: Sending<'_>,
        from: &dyn Fn(bool) -> io::Result<Input>,
        replaced: &mut Replaced<Input>,
        reserved: &AtomicU64,
        asked: Asked<'_>,
    ) -> io::Result<()> {
        let Asked {
            keyframe,
            back,
            want,
        } = asked;
        let name = sending.name;
        let mut input = sending.input.lock_ok().clone();
        let mut precise = false;
        let mut video: Option<SiteSend> = None;
        // The times of the pictures in the encoder.
        let mut times = CodedByPts::<SourceTime>::new(8);
        // What the far end takes: until its `want` says so, 8 bits in the codec every end does.
        let mut takes = Takes::default();
        let mut enc = crate::live::LiveEncoder::new(
            self.settings.codec.unwrap_or(Codec::H264),
            &format!("site link: {name}"),
        );
        // The receivers' tally there, for a source connected to again.
        let mut tally = (false, false);
        let (mut enc_scale, mut period) = (100u32, Duration::from_millis(33));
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
        while self.sending(&sending) {
            replaced.let_go();
            // The far end's wish taken up: the source asked for the size (an IDN source
            // then sends no more; another is scaled down here), the pictures thinned
            // here.
            let new = {
                let mut w = want.lock_ok();
                std::mem::take(&mut w.new).then(|| (w.ask, w.takes.clone()))
            };
            if let Some((new, theirs)) = new {
                if theirs != takes {
                    let best = |c: &[Codec], depth| self.ff.best_codec(c, depth);
                    let (eight, ten) = theirs.codecs(self.settings.codec, self.settings.bits, best);
                    enc.set_codecs(eight, ten);
                    takes = theirs;
                }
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
            let waiting = back.lock_ok().take();
            for b in waiting {
                match b {
                    Back::Tally(program, preview) => {
                        tally = (program, preview);
                        input.set_tally(program, preview);
                    }
                    Back::Meta(xml) => input.send_metadata(&xml),
                }
            }
            // A source the encoder never opened for (sound alone, NDI|HX): reserved what
            // it sends (it kept the first reservation for good); one it
            // opened for, its share and its sound.
            if window.elapsed() >= RESERVE_EVERY {
                let (bytes, dt) = (sending.carried.swap(0, Ordering::Relaxed), window.elapsed());
                beside = super::rate::beside_reserve(bytes, dt);
                let r = if fitted {
                    video_res + beside
                } else {
                    super::rate::carried_reserve(bytes, dt)
                };
                reserved.store(r, Ordering::Relaxed);
                window = Instant::now();
            }
            let Some(ev) = input.recv_but_sound(Duration::from_millis(200)) else {
                continue;
            };
            match ev {
                InputEvent::Video(v) => {
                    let deep = is_deep(&v);
                    let ten = self.settings.bits.ten(deep) && v.rgb.limited && enc.takes_ten();
                    // More than 8 bits can cross: the source connected to again for them.
                    if deep && ten && !precise {
                        log(&format!("{name}: more than 8 bits: received with them"));
                        (input, precise) = (Arc::new(from(true)?), true);
                        // (The one before goes once the sound's thread has taken this one.)
                        let before =
                            std::mem::replace(&mut *sending.input.lock_ok(), input.clone());
                        replaced.keep(before);
                        input.set_max_size(ask.0);
                        input.set_tally(tally.0, tally.1);
                        continue;
                    }
                    // A picture already late is dropped, not queued behind (§N.14.2).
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
                    let time = SourceTime::of(v.header.timestamp, v.header.metadata.as_deref());
                    if let Some(t) = time {
                        times.push(pts, t);
                    }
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
                    let rate = |(w, h): (usize, usize)| {
                        fitted = true;
                        enc_scale = scale;
                        period = Duration::from_secs_f64(fps.1 as f64 / fps.0 as f64);
                        let full = self.fit(w, h, reserved, beside);
                        video_res = full;
                        (full * scale as u64 / 100).max(bitrate_for(1.0, w, h, MIN_BITRATE))
                    };
                    let out = if ten {
                        let own = p.precise.as_deref();
                        enc.encode16(&self.ff, &pic, own, rate, pts, force)?
                    } else {
                        enc.encode(&self.ff, &pic, rate, pts, force)?
                    };
                    // Its memory back to the decoder for the next picture.
                    v.picture.recycle();
                    let Some(out) = out else { continue };
                    for e in out {
                        // (An encoder may give a picture out after later ones went in.)
                        let pts = e.pts.unwrap_or(pts);
                        let codec = enc.codec();
                        let m =
                            video_message(codec, e.keyframe, size, said, pts, &e.extra, &e.data);
                        let m = self.timed(times.take(pts).or(time), m);
                        let out = self.stream(&mut video, name, "video")?;
                        let t = Instant::now();
                        out.send(&m)?;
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
                    let h = &c.header;
                    let m = video_message(
                        c.codec,
                        c.keyframe,
                        (h.width as usize, h.height as usize),
                        (h.frame_rate_n, h.frame_rate_d),
                        c.pts,
                        &c.extra,
                        &c.data,
                    );
                    let time = SourceTime::of(h.timestamp, h.metadata.as_deref());
                    let out = self.stream(&mut video, name, "video")?;
                    sending.carry(out, &self.timed(time, m))?;
                }
                InputEvent::Metadata { kind: 3, xml } => {
                    let out = self.stream(&mut video, name, "video")?;
                    sending.carry(out, &meta_message(&xml))?;
                }
                InputEvent::State(ConnectionState::Lost(why)) => log(&format!("{name}: {why}")),
                _ => {}
            }
        }
        if let Some(s) = &mut video {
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
        let Some((output, gone, times, _receiving)) = self.offers.lock_ok().get(&name).map(|o| {
            let (gone, times) = (o.gone.clone(), o.times.clone());
            // (The first of its streams: with the other's times, whichever it is.)
            if o.receiving.load(Ordering::Relaxed) == 0 {
                times.lock_ok().begin();
            }
            (o.output.clone(), gone, times, Receiving::new(&o.receiving))
        }) else {
            return;
        };
        let mut video = FarVideo::default();
        let mut coded = CodedByPts::<(CodedPicture, Option<Placed>)>::new(8);
        let mut rate = (0u32, 0u32);
        // The bits a sample the output says its pictures have.
        let mut bits = output.color_info().bits;
        let mut opus: Option<crate::opus::OpusDecoder> = None;
        let (mut no_opus, mut no_aac) =
            (NoDecoder::<()>::default(), NoDecoder::<Vec<u8>>::default());
        // Sound packets the decoder refuses.
        let mut bad = idn_open_protocol::log::Throttle::new(DECODE_LOG_EVERY);
        // AAC as the source sent it: decoded here for receivers that take samples, and
        // sent on as it came to those that take AAC.
        let mut aac = AacIn::default();
        let mut count = SoundCount::default();
        while let Ok(Some(m)) = r.recv() {
            // No longer offered here: the output is let go of.
            if gone.load(Ordering::Relaxed) {
                return;
            }
            self.received
                .fetch_add(m.len() as u64 + 4, Ordering::Relaxed);
            // Its time here, by its arrival: what decoding it takes makes it older, no more.
            let (time, m) = parse_timed(&m);
            let placed = time.map(|t| {
                let ours = idn_open_protocol::node::clock::is_our_clock(t.clock);
                let at = At::now();
                times.lock_ok().place(&self.settings.times, t, ours, at)
            });
            match m.first() {
                Some(b'V') => {
                    let Some(v) = parse_video(m) else { continue };
                    if v.fps != rate && v.fps.0 > 0 && v.fps.1 > 0 {
                        rate = v.fps;
                        output.set_frame_rate(rate);
                    }
                    let got = video.unit(&*self.ff, &v, Instant::now());
                    self.video_errors.fetch_add(got.errors, Ordering::Relaxed);
                    for s in got.said {
                        match s {
                            Said::Log(m) => log(&format!("{name}: {m}")),
                            Said::Cant { why, first } => self.cant_decode(&name, why, first),
                            Said::Over => self.refusals.lock_ok().over(&name),
                            Said::Keyframe => {
                                self.send_ctl(json!({"t": "keyframe", "source": name}))
                            }
                        }
                    }
                    if got.fed {
                        coded.push(
                            v.pts,
                            (
                                CodedPicture {
                                    codec: v.codec,
                                    keyframe: v.keyframe,
                                    data: v.data.to_vec(),
                                    extra: v.extra.to_vec(),
                                },
                                placed,
                            ),
                        );
                    }
                    for p in got.pictures {
                        let (c, placed) = match coded.take(p.pts.unwrap_or(v.pts)) {
                            Some((c, placed)) => (Some(c), placed),
                            None => (None, placed),
                        };
                        let now = if p.precise.is_some() { 10 } else { 8 };
                        if std::mem::replace(&mut bits, now) != now {
                            output.set_bits(now);
                        }
                        let (mut frame, deep) = shown(p, c);
                        dated(&mut frame, placed);
                        let _ = match deep {
                            Some(planes) => output.send_planes_precise(frame, planes),
                            None => output.send_planes(frame),
                        };
                    }
                }
                Some(b'A') => {
                    if let Some(block) = parse_audio(m) {
                        let n = block.channels.first().map_or(0, |c| c.len());
                        let opts = count.options(placed, n, block.sample_rate);
                        let _ = output.send_audio(block, opts);
                    }
                }
                // One Opus packet: 20 ms of stereo 48 kHz sound (§N.14.2).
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
                            let opts = count.options(placed, ch[0].len(), 48_000);
                            let _ = output.send_audio(AudioBlock::new(48_000, ch), opts);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            bad.log(&format!("site link: {name}: Opus: {e}"), "packets refused");
                        }
                    }
                }
                Some(b'C') => {
                    let Some(c) = parse_aac(m) else { continue };
                    let (now, opening) = (Instant::now(), !aac.is_open_for(&c.config));
                    if opening && no_aac.waits(&c.config, now) {
                        continue;
                    }
                    let r = aac.decode(&c.config, &c.data, |x| self.ff.open_aac(x));
                    if let Err(AacError::Open(e)) = r {
                        let why = format!("no AAC decoder here: {e}");
                        let first = no_aac.failed(c.config.clone(), now);
                        self.cant_decode(&name, why, first);
                        continue;
                    }
                    if opening && no_aac.opened() {
                        self.refusals.lock_ok().over(&name);
                    }
                    match r {
                        Ok(ch) if !ch.is_empty() => {
                            let mut opts = count.options(placed, ch[0].len(), c.sample_rate);
                            let block = AudioBlock::new(c.sample_rate, ch);
                            opts.coded = Some(c);
                            let _ = output.send_audio(block, opts);
                        }
                        Ok(_) => {}
                        Err(AacError::Open(e) | AacError::Decode(e)) => {
                            bad.log(&format!("site link: {name}: AAC: {e}"), "packets refused");
                        }
                    }
                }
                Some(b'M') => {
                    let _ = output.send_metadata(&String::from_utf8_lossy(&m[1..]));
                }
                _ => {}
            }
        }
    }
}
