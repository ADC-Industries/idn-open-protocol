//! What a receiver asked for, and the frames made for it from each picture and block
//! of sound.

use super::*;

/// [`picture_messages`], but a picture whose encoding panics (a bug) is dropped and logged
/// rather than ending the connection, which the receiver would only re-open into the same
/// failure: drop frames, never stall.
pub(super) fn picture_messages_or_skip(
    f: &Arc<MediaFrame>,
    w: &Wants,
    quality: u8,
    cache: &EncodeCache,
    regions: Option<&mut Regions>,
) -> Vec<Vec<u8>> {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        picture_messages(f, w, quality, cache, regions)
    }));
    r.unwrap_or_else(|_| {
        crate::log::log("dropped a frame: encoding failed (internal error)");
        Vec::new()
    })
}

/// The messages of `f`'s picture (§1.2, §2.4) for a receiver that wants video, in sending
/// order: the HX packet as it came, or SpeedHQ. An interlaced frame gives two field messages
/// (§2.4). With `regions` (`regions/1`, §E.15.3), a progressive 8-bit picture may go as a
/// region update against what this receiver was last sent.
pub(super) fn picture_messages(
    f: &Arc<MediaFrame>,
    w: &Wants,
    quality: u8,
    cache: &EncodeCache,
    regions: Option<&mut Regions>,
) -> Vec<Vec<u8>> {
    if !w.video {
        return Vec::new();
    }
    if let Some((fourcc, _, packet)) = &f.hx_video {
        return vec![hx_video_message(f, w, *fourcc, packet)];
    }
    if f.planes.is_empty() {
        return Vec::new();
    }
    let pic = ShqPicture::new(f, w, quality, cache);
    // Changed regions only (§E.15.3), for a progressive 8-bit picture: then no whole
    // picture follows.
    // (Made from the samples: read from where they are now, if they weren't yet.)
    if let Some(rs) = regions.filter(|_| !f.interlaced && f.precise.is_none() && !sixteen_on_gpu(f))
        && f.planes.bring()
        && let Some(m) = pic.regions_message(rs)
    {
        return vec![m];
    }
    // (Fields 1 and 2, or 0: the whole frame.)
    let (fields, h): (&[u32], usize) = if f.interlaced {
        (&[1, 2], pic.height / 2)
    } else {
        (&[0], pic.height)
    };
    fields
        .iter()
        .filter_map(|&field| pic.shq_message(field, h))
        .collect()
}

/// An HX picture as it came (§7.1). HX has no proxy rendition here; the full stream is
/// sent (§7.3 open question).
fn hx_video_message(f: &MediaFrame, w: &Wants, fourcc: [u8; 4], packet: &[u8]) -> Vec<u8> {
    let vh = VideoHeader {
        fourcc,
        width: f.width as u32,
        height: f.height as u32,
        frame_rate_n: f.frame_rate.0,
        frame_rate_d: f.frame_rate.1,
        aspect_ratio: f.width as f32 / f.height as f32,
        field_id: 0,
        stream: 1,
        timecode: f.timecode,
        timestamp: f.timestamp,
        metadata: frame_metadata(f),
    };
    Frame {
        kind: kind::VIDEO,
        scrambled: !w.plain,
        version: 0,
        ext: vh.encode(),
        payload: packet.to_vec(),
    }
    .encode()
}

/// One picture made into SpeedHQ for one receiver: its coded size and the planes to code,
/// shared by the regions message and the field or frame messages.
struct ShqPicture<'a> {
    f: &'a Arc<MediaFrame>,
    w: &'a Wants,
    cache: &'a EncodeCache,
    quality: u8,
    /// The receiver's size (`target_size`), which the planes are scaled to.
    target: (usize, usize),
    /// The frame's own size: not the proxy, nor a size the receiver asked for.
    full_size: bool,
    /// The coded size: `target`, its height rounded down to even.
    width: usize,
    height: usize,
    /// The picture scaled to `target` (the proxy, or a size the receiver asked for),
    /// made only if an encode actually needs it.
    scaled: std::cell::OnceCell<Arc<Vec<Plane>>>,
    options: EncodeOptions,
}

impl<'a> ShqPicture<'a> {
    fn new(f: &'a Arc<MediaFrame>, w: &'a Wants, quality: u8, cache: &'a EncodeCache) -> Self {
        let target = target_size(f, w);
        let (width, height) = target;
        ShqPicture {
            f,
            w,
            cache,
            quality,
            target,
            full_size: target == (f.width, f.height),
            width,
            // NDI senders round the frame height down to even (§2.4), progressive or not;
            // the encoder ignores the extra plane row.
            height: if height > 1 { height & !1 } else { height },
            scaled: std::cell::OnceCell::new(),
            options: EncodeOptions {
                quality,
                new_format: w.new_format,
                short_dc: w.short_dc,
                ..Default::default()
            },
        }
    }

    /// The picture to encode: the frame's own planes, or scaled to the receiver's size.
    fn planes(&self) -> &Arc<Vec<Plane>> {
        if self.full_size {
            self.f.planes.made()
        } else {
            let (w, h) = self.target;
            self.scaled
                .get_or_init(|| self.cache.scaled.planes_for(self.f, w, h))
        }
    }

    /// A video message of this picture: `h` rows of field `field_id` (0: the whole frame).
    fn message(&self, fourcc: [u8; 4], h: usize, field_id: u32, payload: &[u8]) -> Vec<u8> {
        let f = self.f;
        // The second field's timecode is half a frame later, rounded down (§2.4).
        let frame_dur = (10_000_000u64 * f.frame_rate.1 as u64 + f.frame_rate.0 as u64 / 2)
            / f.frame_rate.0.max(1) as u64;
        let vh = VideoHeader {
            fourcc,
            width: self.width as u32,
            height: h as u32,
            frame_rate_n: f.frame_rate.0,
            frame_rate_d: f.frame_rate.1,
            aspect_ratio: self.width as f32 / self.height as f32,
            field_id,
            stream: u32::from(!self.w.low),
            timecode: f.timecode
                + if field_id == 2 {
                    (frame_dur / 2) as i64
                } else {
                    0
                },
            timestamp: f.timestamp,
            // Only the first message of a frame carries the frame's metadata.
            metadata: if field_id == 2 {
                None
            } else {
                frame_metadata(f)
            },
        };
        Frame::encode_parts(kind::VIDEO, 0, !self.w.plain, &vh.encode(), payload)
    }

    /// Changed regions only (§E.15.3): against what this receiver was last sent; a whole
    /// frame at first, after a change of size or format, every REFRESH, when asked, or
    /// when more than half the picture changed. Gives the region update, or `None` when
    /// the whole picture goes; either way the picture becomes `rs.pending`.
    fn regions_message(&self, rs: &mut Regions) -> Option<Vec<u8>> {
        let (f, w) = (self.f, self.w);
        let (width, height) = (self.width, self.height);
        let due = rs.refresh.load(Ordering::Relaxed)
            || rs
                .last_whole
                .is_none_or(|t| t.elapsed() >= crate::regions::REFRESH);
        let base = rs.sent.as_ref().filter(|s| {
            !due && s.fourcc == f.fourcc
                && s.size == (width, height)
                && s.new_format == w.new_format
        });
        let unchanged =
            base.is_some_and(|s| s.content_id.is_some() && s.content_id == f.content_id);
        let rects = match base {
            Some(_) if unchanged => Some(Vec::new()),
            Some(s) => crate::regions::changed(&s.planes, self.planes(), width, height)
                .filter(|d| !d.mostly_changed())
                .map(|d| d.rects),
            None => None,
        };
        let planes = match base {
            Some(s) if unchanged => s.planes.clone(),
            _ => self.planes().clone(),
        };
        let base_id = base.and_then(|s| s.content_id);
        let mut message = None;
        if let Some(rects) = &rects {
            let key = f.content_id.zip(base_id).map(|(id, b)| CacheKey {
                content: id,
                new_format: w.new_format,
                short_dc: w.short_dc,
                size: (width, height),
                quality: self.quality,
                field_id: 0,
                base: Some(b),
                precise: false,
            });
            let payload = self.cache.shq.get_or_encode(key, || {
                let coded: Vec<_> = rects
                    .iter()
                    .map(|&r| {
                        let part = crate::regions::crop(&planes, width, height, r);
                        let inp = EncodeInput {
                            fourcc: f.fourcc,
                            width: r.w,
                            height: r.h,
                            planes: &part,
                            precise: None,
                        };
                        (r, encode(&inp, &self.options))
                    })
                    .collect();
                crate::regions::payload(f.fourcc.bytes(), &coded)
            });
            message = Some(self.message(crate::regions::FOURCC, height, 0, &payload));
        }
        rs.pending = Some(RegionRef {
            planes,
            content_id: f.content_id,
            fourcc: f.fourcc,
            size: (width, height),
            new_format: w.new_format,
            whole: rects.is_none(),
        });
        message
    }

    /// Field `field_id` (1, 2; 0: the whole frame), `h` rows, as SpeedHQ: from the cache
    /// when another receiver had it coded the same way, else on the GPU where the picture
    /// is, else on the CPU. `None`: nothing coded (a picture only on the GPU that it
    /// couldn't encode).
    fn shq_message(&self, field_id: u32, h: usize) -> Option<Vec<u8>> {
        let (f, w) = (self.f, self.w);
        let (width, height) = (self.width, self.height);
        // On the GPU in 16 bits: coded from them there at every size, shrunk in 16 bits too.
        let on_gpu = sixteen_on_gpu(f);
        let deep = on_gpu && field_id == 0 && w.new_format;
        // The frame's 16-bit planes are at its own size: a receiver that asked for a
        // smaller picture is coded from the scaled 8-bit planes, as the proxy is
        // (coded from them at the small size, it got the picture's top-left corner).
        // (The proxy of a picture no wider than it is the full receivers' payload where the
        // GPU has 16 bits, so it is from these too where the GPU couldn't.)
        let full = field_id == 0 && !w.low && w.new_format;
        let precise = f
            .precise
            .as_deref()
            .filter(|_| (full || deep) && self.full_size);
        let key = f.content_id.map(|id| CacheKey {
            content: id,
            new_format: w.new_format,
            short_dc: w.short_dc,
            size: (width, height),
            quality: self.quality,
            field_id,
            base: None,
            precise: precise.is_some() || deep,
        });
        let payload = self.cache.shq.get_or_encode(key, || {
            // On the GPU, where the picture is (§E.27): at its size, or shrunk there
            // first for a receiver that asked for a smaller one (the proxy). (Not from 8
            // bits there where the samples have 16.)
            #[cfg(feature = "gpu")]
            if field_id == 0
                && w.new_format
                && (on_gpu || f.precise.is_none())
                && let Some(pic) = &f.gpu
                && let Some(hand) = self.cache.gpu.hand_for(f)
            {
                let at_size = if (width, height & !1) == (f.width, f.height & !1) {
                    Some(pic.clone())
                } else {
                    let scaled = &self.cache.scaled;
                    scaled.gpu_for(&self.cache.gpu, &hand, f, width, height)
                };
                if let Some(p) = at_size
                    && let Some(bytes) =
                        self.cache
                            .gpu
                            .encode(f, &p, f.fourcc, width, height, &self.options)
                {
                    return bytes;
                }
            }
            // On the GPU only, and it couldn't, or its samples were taken back before they were
            // read: no picture this time.
            if !f.planes.bring() {
                return Vec::new();
            }
            let sizes;
            let field;
            let planes: &[Plane] = if precise.is_some() {
                // (Coded from the 16 bits: of these only the sizes are looked at.)
                sizes = crate::picture::sizes_only(&f.planes.sizes());
                &sizes
            } else if field_id == 0 {
                self.planes()
            } else {
                field = field_planes(self.planes(), (field_id - 1) as usize);
                &field
            };
            encode(
                &EncodeInput {
                    fourcc: f.fourcc,
                    width,
                    height: h,
                    planes,
                    precise: precise.map(|v| v.as_slice()),
                },
                &self.options,
            )
        });
        (!payload.is_empty()).then(|| self.message(f.fourcc.bytes(), h, field_id, &payload))
    }
}

/// The block's sound message for a receiver that wants sound (§2.5): HX's AAC as it
/// came, a file's own AAC for an input that takes it, else float (`audio-f32/1`) or
/// FOWT. `None`: nothing to send.
pub(super) fn sound_message(f: &Arc<MediaFrame>, w: &Wants, cache: &EncodeCache) -> Option<Bytes> {
    if let Some((packet, samples, channels)) = &f.hx_audio {
        return Some(hx_sound_message(f, w, packet, *samples, *channels).into());
    }
    // A file's own AAC, for an input that takes it (§E.19.2): not decoded and sent as
    // float.
    if w.aac
        && let Some(c) = cache.sound.coded_for(f.content_id)
    {
        return Some(aac_sound_message(f, w, &c).into());
    }
    if f.audio.is_empty() {
        return None;
    }
    // Made once for every receiver that takes the block the same way.
    // (A block without an account is the same for both kinds.)
    let with_account = w.account && f.account.is_some();
    let key = (w.audio_f32, w.plain, w.channels.clone(), with_account);
    cache
        .sound
        .sent_for(f, key, || pcm_sound_message(f, w).map(Bytes::from))
}

/// HX sound (AAC) as it came with the frame.
fn hx_sound_message(
    f: &MediaFrame,
    w: &Wants,
    packet: &[u8],
    samples: u32,
    channels: u32,
) -> Vec<u8> {
    let ah = AudioHeader {
        fourcc: crate::hx::FOURCC_AAC,
        samples,
        channels,
        sample_rate: f.sample_rate,
        timecode: f.timecode,
        timestamp: f.timestamp,
        metadata: None,
        account: None,
    };
    Frame {
        kind: kind::AUDIO,
        scrambled: !w.plain,
        version: 1,
        ext: ah.encode(),
        payload: packet.to_vec(),
    }
    .encode()
}

/// A file's own AAC as a compressed packet (§E.19.2). With the block's account, as in the
/// other forms, where a sample of the one is a sample of the other: not where the block was
/// made at another rate than the AAC has.
fn aac_sound_message(f: &MediaFrame, w: &Wants, c: &crate::codec::CodedAudio) -> Vec<u8> {
    let alike = f.sample_rate == c.sample_rate
        && f.audio
            .first()
            .is_some_and(|a| a.len() == c.samples as usize);
    let ah = AudioHeader {
        fourcc: crate::hx::FOURCC_AAC,
        samples: c.samples,
        channels: c.channels,
        sample_rate: c.sample_rate,
        timecode: f.timecode,
        timestamp: f.timestamp,
        metadata: None,
        account: f.account.filter(|_| w.account && alike),
    };
    let packet = crate::hx::CompressedPacket {
        fourcc: crate::hx::FOURCC_AAC,
        pts: f.timecode,
        dts: f.timecode,
        counter: f.content_id.unwrap_or(0) & 0x7fff_ffff_ffff_ffff,
        flags: crate::hx::FLAG_KEYFRAME,
        data: &c.data,
        extra: &c.config,
    };
    Frame::encode_parts(kind::AUDIO, 1, !w.plain, &ah.encode(), &packet.encode())
}

/// The block as float (`audio-f32/1`, §E.6) or FOWT (§2.5), with the channels the
/// receiver asked for, and the block's account for one that takes it (`audio-account/1`).
/// `None`: every listed channel is one the source lacks.
fn pcm_sound_message(f: &MediaFrame, w: &Wants) -> Option<Vec<u8>> {
    let (audio, metadata) = pick_channels(&f.audio, w);
    // The block's own metadata (the site clock's tag, §C.3) goes with the channel list.
    let metadata = crate::ext::join_metadata(metadata, f.metadata.as_deref());
    let samples = audio.first()?.len() as u32;
    let (fourcc, payload) = if w.audio_f32 {
        (crate::media::FOURCC_IDF3, crate::media::idf3_encode(&audio))
    } else {
        (AudioHeader::FOWT, fowt_encode(&audio))
    };
    let ah = AudioHeader {
        fourcc,
        samples,
        channels: audio.len() as u32,
        sample_rate: f.sample_rate,
        timecode: f.timecode,
        timestamp: f.timestamp,
        metadata,
        account: f.account.filter(|_| w.account),
    };
    Some(
        Frame {
            kind: kind::AUDIO,
            scrambled: !w.plain,
            version: 1,
            ext: ah.encode(),
            payload,
        }
        .encode(),
    )
}

pub(super) fn parse_wants(e: &crate::control::Element, low: bool) -> Wants {
    let b = |k: &str| e.attr(k) == Some("true");
    // Out of range (a port above 65535 or 0, an id above u32) = transport not offered,
    // rather than a truncated port that points somewhere else.
    let port = |k: &str| {
        e.attr(k)
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p != 0)
    };
    let id = |k: &str| e.attr(k).and_then(|v| v.parse::<u32>().ok());
    let quic = match (
        port("video_quic_port_v1"),
        id("video_quic_id_v1"),
        id("audio_quic_id_v1"),
    ) {
        (Some(p), Some(v), Some(a)) => Some((p, v, a)),
        _ => None,
    };
    let udp = match (
        port("video_unicast_port_v2"),
        id("video_unicast_id_v2"),
        port("audio_unicast_port_v2"),
        id("audio_unicast_id_v2"),
    ) {
        (Some(vp), Some(vi), Some(ap), Some(ai)) => Some(((vp, vi), (ap, ai))),
        _ => None,
    };
    let tcp = match (port("video_tcp_port_v1"), port("audio_tcp_port_v1")) {
        (Some(v), Some(a)) => Some((v, a)),
        _ => None,
    };
    let multicast = b("video_multicast_v2") || b("audio_multicast_v2");
    let new_format = e.flag_present("shq_skip_block");
    let short_dc = new_format && e.flag_present("shq_short_dc");
    let audio_f32 = e.attr("x_idn_audio") == Some("f32");
    let audio_ms = e
        .attr("x_idn_audio_ms")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| (1..=100).contains(n));
    let squic = crate::squic::Offer::parse(e);
    let frames = e.attr("x_idn_frames") == Some("1");
    let size = e.attr("x_idn_size").and_then(parse_size);
    let every = e
        .attr("x_idn_every")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| EVERY_RANGE.contains(n));
    let precise = e.attr("x_idn_precise") == Some("1");
    let regions = e.attr("x_idn_regions") == Some("1");
    let mc_encrypted = e.attr("x_idn_mc") == Some("1");
    let aac = e
        .attr("x_idn_acodec")
        .is_some_and(|l| l.split(',').any(|c| c.trim() == "aac"));
    let codecs = e
        .attr("x_idn_codec")
        .map(crate::codec::parse_names)
        .unwrap_or_default();
    let codec_use = e.attr("x_idn_codec_use").map(str::to_owned);
    // The most bits its decoders take; not said, or no such number, 8.
    let codec_depth = match e.attr("x_idn_codec_bits").map(str::parse::<u8>) {
        Some(Ok(10..=16)) => crate::picture::Depth::Sixteen,
        _ => crate::picture::Depth::Eight,
    };
    let channels = e
        .attr("x_idn_channels")
        .and_then(crate::ext::parse_channel_list);
    Wants {
        video: b("video"),
        audio: b("audio"),
        audio_ms,
        new_format,
        short_dc,
        low,
        quic,
        udp,
        tcp,
        multicast,
        audio_f32,
        // (By what both ends listed, not by what is asked here: `wants_now`.)
        account: false,
        udp_short: false,
        squic,
        frames,
        size,
        every,
        precise,
        regions,
        mc_encrypted,
        aac,
        codecs,
        codec_use,
        codec_depth,
        channels,
        plain: false,
    }
}

/// A block's channels for a receiver that asked for some (`channels/1`, §E.21.2): the
/// listed ones the source has, in the listed order, and the metadata saying which.
/// Multicast blocks are for everyone and stay whole.
/// (The channels lent, not copied: each receiver with a list copied its channels per
/// frame.)
pub(super) fn pick_channels<'a>(
    audio: &'a [crate::samples::Samples],
    w: &Wants,
) -> (Vec<&'a [f32]>, Option<String>) {
    match w.channels.as_deref().filter(|_| !w.plain) {
        Some(list) => {
            let (picked, meta) = channels_picked(audio, list);
            (picked, Some(meta))
        }
        None => (audio.iter().map(|c| &**c).collect(), None),
    }
}

/// The channels of `list` a block has, in that order, lent, and the metadata saying which
/// (`channels/1`, §E.21.2); also for this process's inputs ([`crate::local`]).
pub(crate) fn channels_picked<'a>(
    audio: &'a [crate::samples::Samples],
    list: &[u16],
) -> (Vec<&'a [f32]>, String) {
    let kept: Vec<u16> = list
        .iter()
        .copied()
        .filter(|&c| (c as usize) < audio.len())
        .collect();
    let picked = kept.iter().map(|&c| &*audio[c as usize]).collect();
    let meta = crate::ext::channels_metadata(&kept, audio.len());
    (picked, meta)
}

/// `WIDTHxHEIGHT`, both above 0 (`adapt/1`, §E.16.2).
pub(super) fn parse_size(s: &str) -> Option<(u32, u32)> {
    idn_common::text::parse_size(s).map(|(w, h)| (w as u32, h as u32))
}

/// An `ndi_version` `sdk` ("4.2.0.0", "6.3.2.0") is `min` (major, minor) or later.
pub(super) fn sdk_at_least(sdk: &str, min: [u32; 2]) -> bool {
    let mut parts = sdk.trim().split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let v = [parts.next().unwrap_or(0), parts.next().unwrap_or(0)];
    v >= min
}

/// The size a receiver gets: inside the size it asked for (keeping the aspect ratio,
/// even, never up, §E.16.2), or the 640-wide proxy (§1.5), or the picture's own.
pub(super) fn target_size(f: &MediaFrame, w: &Wants) -> (usize, usize) {
    fit_size((f.width, f.height), w)
}

/// [`target_size`] for a picture of `fw` × `fh`.
pub(super) fn fit_size((fw, fh): (usize, usize), w: &Wants) -> (usize, usize) {
    if let Some((mw, mh)) = w.size {
        let s = (mw as f64 / fw.max(1) as f64).min(mh as f64 / fh.max(1) as f64);
        if s < 1.0 {
            let inside = Some((mw as usize, mh as usize));
            let (tw, th) = crate::scale::fit_within((fw, fh), inside, 16);
            let (tw, th) = (tw.min(fw), th.min(fh));
            // An exact fraction of the picture up to 3% larger than asked instead (a 1080p
            // camera to a switcher's 476 × 268 multiview tile: 480 × 270): the whole-block
            // means are the scaler's fast path (the weighted one took a test camera from
            // 11% to 28% of a core); the receiver fits what it gets to its rectangle.
            let k = (fw as f64 / tw as f64).floor() as usize;
            if k >= 2
                && fw.is_multiple_of(k)
                && fh.is_multiple_of(k)
                && (fw / k).is_multiple_of(2)
                && (fh / k).is_multiple_of(2)
                && (fw / k) as f64 <= tw as f64 * 1.03
                && (fh / k) as f64 <= th as f64 * 1.03
            {
                return (fw / k, fh / k);
            }
            return (tw, th);
        }
    }
    if w.low && fw > 640 {
        (
            640,
            (((fh * 640) as f64 / fw as f64).round() as usize).max(2) & !1,
        )
    } else {
        (fw, fh)
    }
}

/// The picture scaled to `w` × `h` (area averaging), chroma keeping its subsampling.
pub(super) fn scaled(f: &MediaFrame, w: usize, h: usize) -> Vec<Plane> {
    f.planes
        .iter()
        .zip(scaled_sizes(f, w, h))
        .map(|(p, (nw, nh))| crate::scale::area(p, nw as usize, nh as usize))
        .collect()
}

/// The sizes of `f`'s planes scaled to `w` × `h`: chroma keeps its subsampling relative
/// to luma.
pub(super) fn scaled_sizes(f: &MediaFrame, w: usize, h: usize) -> Vec<(u32, u32)> {
    f.planes
        .sizes()
        .into_iter()
        .map(|(pw, ph)| {
            (
                (pw * w).div_ceil(f.width.max(1)) as u32,
                (ph * h).div_ceil(f.height.max(1)) as u32,
            )
        })
        .collect()
}

/// Whether `f`, on `gpu`, is encoded there for a receiver wanting `w`: at its own size, or
/// shrunk there first (the 640-wide proxy of a 1080p or 2160p picture), where the GPU takes
/// a picture of that layout and size.
#[cfg(feature = "gpu")]
pub(super) fn gpu_size_ok(f: &MediaFrame, w: &Wants, gpu: &GpuShq) -> bool {
    let (tw, th) = target_size(f, w);
    if !gpu.takes(f.fourcc, tw, th) {
        return false;
    }
    if (tw, th) == (f.width, f.height) {
        return true;
    }
    f.gpu.as_ref().is_some_and(|pic| {
        let sizes = scaled_sizes(f, tw, th);
        let n = sizes.len().min(pic.planes.len());
        crate::gpu::PlaneShrink::fits_any(&pic.planes[..n], &sizes[..n])
    })
}

/// Whether `f` is on the GPU in 16 bits a sample: encoded there at high precision (§3.9.5).
pub(super) fn sixteen_on_gpu(f: &MediaFrame) -> bool {
    #[cfg(feature = "gpu")]
    let sixteen = f
        .gpu
        .as_ref()
        .is_some_and(|g| g.desc.depth == crate::picture::Depth::Sixteen);
    #[cfg(not(feature = "gpu"))]
    let sixteen = {
        let _ = f;
        false
    };
    sixteen
}

/// Lines `first, first + 2, …` of each plane (one field of an interlaced frame).
pub(super) fn field_planes(planes: &[Plane], first: usize) -> Vec<Plane> {
    planes
        .iter()
        .map(|p| {
            let rows: Vec<usize> = (first..p.height).step_by(2).collect();
            let mut data = Vec::with_capacity(rows.len() * p.width);
            for y in &rows {
                data.extend_from_slice(&p.data[y * p.width..(y + 1) * p.width]);
            }
            Plane {
                width: p.width,
                height: rows.len(),
                data,
            }
        })
        .collect()
}

pub(super) fn frame_metadata(f: &MediaFrame) -> Option<String> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let m = f.metadata.as_ref()?;
    if m.len() > MAX_FRAME_METADATA {
        if !WARNED.swap(true, Ordering::Relaxed) {
            crate::log::log(&format!(
                "per-frame metadata of {} bytes left off (at most {MAX_FRAME_METADATA}); send it as a metadata message instead",
                m.len()
            ));
        }
        return None;
    }
    Some(m.clone())
}

#[cfg(all(test, feature = "gpu"))]
mod tests {
    use super::*;
    use crate::gpu::{GpuHandIn, GpuPicture, open_device, slot_layout};
    use crate::picture::{Depth, PictureDesc, Planes8, sizes_only};
    use crate::shq::Plane16;

    const W: usize = 64;
    const H: usize = 32;

    /// A flat 4:2:2 picture on the GPU, luma `y` (as 16 bits) and grey.
    fn on_gpu(hand: &GpuHandIn, depth: Depth, y: u16) -> GpuPicture {
        let desc = match depth {
            Depth::Eight => PictureDesc::eight(Fourcc::Shq2, W as u32, H as u32),
            Depth::Sixteen => PictureDesc::sixteen(Fourcc::Shq2, W as u32, H as u32, 16),
        };
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), depth);
        let mut data = Vec::with_capacity(bytes as usize);
        for (k, p) in planes.iter().enumerate() {
            data.resize(p.offset as usize, 0);
            let v = if k == 0 { y } else { 128 << 8 };
            let n = p.row_bytes as usize * p.height as usize;
            match depth {
                Depth::Eight => data.extend(std::iter::repeat_n((v >> 8) as u8, n)),
                Depth::Sixteen => {
                    data.extend(std::iter::repeat_n(v.to_le_bytes(), n / 2).flatten());
                }
            }
        }
        data.resize(bytes as usize, 0);
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        GpuPicture::new(Arc::new(buffer), planes, desc)
    }

    /// The same in memory, in 16 bits.
    fn in_memory(y: u16) -> Arc<Vec<Plane16>> {
        let planes = Fourcc::Shq2.plane_sizes(W, H).into_iter().enumerate();
        let plane = |(k, (width, height)): (usize, (usize, usize))| Plane16 {
            width,
            height,
            data: vec![if k == 0 { y } else { 128 << 8 }; width * height],
        };
        Arc::new(planes.map(plane).collect())
    }

    /// A picture of 16 bits on the GPU goes to a network receiver at high precision, its
    /// samples in memory or not, encoded once for all; one whose 16 bits are in memory and
    /// only 8 on the GPU is coded from memory, as before.
    #[test]
    fn sixteen_bits_on_the_gpu_are_encoded_there() {
        let Some(hand) = open_device("test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        if !crate::node::video::shq_on_gpu_allowed() {
            idn_common::testing::skip("gpu", "SpeedHQ on the GPU is off here");
            return;
        }
        // 100 3/8, 120 and 60 of 255.
        let (fine, memory, coarse) = (803 << 5, 120 << 8, 60 << 8);
        for (depth, gpu, precise, want) in [
            (Depth::Sixteen, fine, None, fine),
            (Depth::Sixteen, fine, Some(memory), fine),
            (Depth::Eight, coarse, Some(memory), memory),
        ] {
            let precise = precise.map(in_memory);
            let f = Arc::new(MediaFrame {
                width: W,
                height: H,
                planes: match &precise {
                    Some(p) => Planes8::from_sixteen(p.clone()),
                    None => sizes_only(&Fourcc::Shq2.plane_sizes(W, H)).into(),
                },
                precise,
                gpu: Some(on_gpu(&hand, depth, gpu)),
                content_id: Some(1),
                ..Default::default()
            });
            let cache = EncodeCache::default();
            cache.gpu.hand.lock_ok().hand = Some(hand.clone());
            let wants = Wants {
                video: true,
                new_format: true,
                short_dc: true,
                ..Default::default()
            };
            for _ in 0..2 {
                let m = picture_messages(&f, &wants, 80, &cache, None);
                assert_eq!(m.len(), 1, "a picture");
                let (fr, _) = Frame::decode(&m[0], &Default::default()).unwrap().unwrap();
                assert_eq!(fr.payload[6] & 7, 4, "high precision, no short DC");
                let vp = crate::shq::VideoParams {
                    fourcc: Fourcc::Shq2.bytes(),
                    width: W as u32,
                    height: H as u32,
                    field_id: 0,
                };
                let pic =
                    crate::shq::decode_precise(&vp, &fr.payload, &Default::default()).unwrap();
                let y = &pic.precise.expect("a new-format payload")[0].data;
                assert!(y.iter().all(|&v| v == want), "{} for {want}", y[0]);
            }
            assert_eq!(cache.shq.encodes(), 1, "once for both");
            // (Nobody asked for 8 bits, here or on the GPU.)
            assert!(f.precise.is_none() || !f.planes.is_made());
            assert!(cache.gpu.narrow.lock_ok().is_none());
        }
    }

    /// The luma a receiver wanting `w` gets of `f`, a flat picture of this many samples a row,
    /// and whether it was coded at high precision.
    fn luma_sent(f: &Arc<MediaFrame>, w: &Wants, cache: &EncodeCache, width: u32) -> (u16, bool) {
        let m = picture_messages(f, w, 80, cache, None);
        assert_eq!(m.len(), 1, "a picture");
        let (fr, _) = Frame::decode(&m[0], &Default::default()).unwrap().unwrap();
        let vh = VideoHeader::parse(&fr.ext).unwrap();
        assert_eq!(vh.width, width);
        let vp = crate::shq::VideoParams {
            fourcc: vh.fourcc,
            width: vh.width,
            height: vh.height,
            field_id: vh.field_id,
        };
        let pic = crate::shq::decode_precise(&vp, &fr.payload, &Default::default()).unwrap();
        let y = &pic.precise.expect("a new-format payload")[0].data;
        assert!(y.iter().all(|v| *v == y[0]), "flat");
        (y[0], pic.high_precision)
    }

    /// The proxy and a smaller size of a 16-bit picture on the GPU keep its bits: shrunk and
    /// coded there in 16, never rounded. The proxy of a picture no wider than it is the full
    /// receiver's payload. An 8-bit picture's are coded in 8, as before.
    #[test]
    fn smaller_sizes_of_16_bits_on_the_gpu_keep_them() {
        let Some(hand) = open_device("test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        if !crate::node::video::shq_on_gpu_allowed() {
            idn_common::testing::skip("gpu", "SpeedHQ on the GPU is off here");
            return;
        }
        let full = Wants {
            video: true,
            new_format: true,
            ..Default::default()
        };
        let proxy = Wants {
            low: true,
            ..full.clone()
        };
        let small = Wants {
            size: Some((32, 16)),
            ..full.clone()
        };
        // 100 3/8 of 255, and what is left of it in 8 bits.
        for (depth, want) in [(Depth::Sixteen, 803 << 5), (Depth::Eight, 100 << 8)] {
            let f = Arc::new(MediaFrame {
                width: W,
                height: H,
                planes: sizes_only(&Fourcc::Shq2.plane_sizes(W, H)).into(),
                gpu: Some(on_gpu(&hand, depth, 803 << 5)),
                content_id: Some(1),
                ..Default::default()
            });
            let cache = EncodeCache::default();
            cache.gpu.hand.lock_ok().hand = Some(hand.clone());
            let got = (want, depth == Depth::Sixteen);
            assert_eq!(luma_sent(&f, &full, &cache, 64), got);
            assert_eq!(luma_sent(&f, &proxy, &cache, 64), got);
            assert_eq!(cache.shq.encodes(), 1, "one payload for both");
            assert_eq!(luma_sent(&f, &small, &cache, 32), got);
            assert_eq!(cache.shq.encodes(), 2);
            assert!(cache.gpu.narrow.lock_ok().is_none(), "nothing rounded");
        }
    }

    /// The application gives another GPU: the next pictures are encoded on that one, and
    /// shrunk there; one handed over before it, still on the first, on neither.
    #[test]
    fn a_second_gpus_pictures_are_encoded_there() {
        let open = || open_device("test", false);
        let (Some(first), Some(second)) = (open(), open()) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        if !crate::node::video::shq_on_gpu_allowed() {
            idn_common::testing::skip("gpu", "SpeedHQ on the GPU is off here");
            return;
        }
        let full = Wants {
            video: true,
            new_format: true,
            ..Default::default()
        };
        let small = Wants {
            size: Some((32, 16)),
            ..full.clone()
        };
        let picture = |hand: &GpuHandIn, y: u16| {
            Arc::new(MediaFrame {
                width: W,
                height: H,
                planes: sizes_only(&Fourcc::Shq2.plane_sizes(W, H)).into(),
                gpu: Some(on_gpu(hand, Depth::Sixteen, y)),
                handed: Some(Instant::now()),
                ..Default::default()
            })
        };
        let cache = EncodeCache::default();
        assert!(cache.gpu.hand.lock_ok().give(Some(first.clone())));
        assert!(!cache.gpu.hand.lock_ok().give(Some(first.clone())));
        let of_first = picture(&first, 803 << 5);
        for (w, width) in [(&full, 64), (&small, 32)] {
            assert_eq!(luma_sent(&of_first, w, &cache, width), (803 << 5, true));
        }
        assert!(cache.gpu.made());
        let late = picture(&first, 803 << 5);
        assert!(cache.gpu.hand.lock_ok().give(Some(second.clone())));
        for left in cache.another_gpu() {
            left.done();
        }
        assert!(!cache.gpu.made());
        for w in [&full, &small] {
            assert!(picture_messages(&late, w, 80, &cache, None).is_empty());
            assert!(picture_messages(&of_first, w, 80, &cache, None).is_empty());
        }
        let of_second = picture(&second, 401 << 5);
        for (w, width) in [(&full, 64), (&small, 32)] {
            assert_eq!(luma_sent(&of_second, w, &cache, width), (401 << 5, true));
        }
        // None any more: nothing of it is kept.
        assert!(cache.gpu.hand.lock_ok().give(None));
        cache.let_go_gpu();
        assert!(cache.gpu.encoder.lock_ok().is_none() && !cache.gpu.made());
        assert!(picture_messages(&of_second, &full, 80, &cache, None).is_empty());
    }

    /// What pictures say of encoding on the GPU: 16 bits there also for a receiver on changed
    /// regions, which they never go as, and 8 bits not; a layout the GPU doesn't encode never.
    /// A frame without one between them changes nothing.
    #[test]
    fn a_receiver_on_regions_gets_16_bits_from_the_gpu() {
        let Some(hand) = open_device("test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let cache = EncodeCache::default();
        cache.gpu.hand.lock_ok().hand = Some(hand.clone());
        let wants = Wants {
            video: true,
            new_format: true,
            ..Default::default()
        };
        let picture = |fourcc: Fourcc, depth| MediaFrame {
            fourcc,
            width: W,
            height: H,
            planes: sizes_only(&fourcc.plane_sizes(W, H)).into(),
            gpu: Some(on_gpu(&hand, depth, 100 << 8)),
            ..Default::default()
        };
        let none = MediaFrame::default();
        let mut seen = ForGpu::default();
        // (whether it is encoded there without regions, and with them)
        let mut look = |f: &MediaFrame| {
            seen.look(f, &wants, &cache);
            (seen.whole(false), seen.whole(true))
        };
        // (Before the first picture, as an 8-bit one.)
        assert_eq!(look(&none), (true, false));
        for (f, want) in [
            (picture(Fourcc::Shq2, Depth::Sixteen), (true, true)),
            (picture(Fourcc::Shq2, Depth::Eight), (true, false)),
            (picture(Fourcc::Shq7, Depth::Eight), (false, false)),
        ] {
            assert_eq!(look(&f), want);
            assert_eq!(look(&none), want, "none after it");
        }
    }
}
