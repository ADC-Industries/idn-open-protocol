//! What an input delivers: pictures, sound, compressed media, events, and its statistics.

use super::*;
use crate::picture::{Depth, PictureDesc};
use idn_common::waiting::Age;

/// A decoded picture: a whole frame, an interlaced source's too (its two fields woven,
/// [`VideoHeader::interlaced`] true); one field of it with [`InputConfig::raw_fields`].
#[derive(Debug, Clone)]
pub struct VideoIn {
    /// The picture's colour description: colour space, range, bit depth. The defaults
    /// (BT.709 SDR, limited range, 8 bits) apply where the source says nothing. Of
    /// compressed video whose source says nothing: what the video itself declares; and 10
    /// bits at least where the picture came with more than 8.
    pub color: crate::ext::ColorInfo,
    /// Frame information: size, frame rate, timestamps, per-frame metadata.
    pub header: VideoHeader,
    /// The decoded Y'CbCr planes (and alpha, for sources with alpha). With
    /// [`InputConfig::precise_only`] a picture's 8-bit planes may have sizes and no samples:
    /// those are in [`precise`](Picture::precise).
    pub picture: Picture,
    /// The picture as RGBA, `width * height * 4` bytes, if [`InputConfig::rgba`] asked
    /// for it. Give the buffer back with [`Input::recycle_rgba`] when done with it.
    pub rgba: Option<Vec<u8>>,
    /// How this picture's Y'CbCr becomes RGB (matrix, range, transfer), as the RGBA
    /// conversion does it: for converting elsewhere, in a GPU's shader (idn-display).
    pub rgb: ColorConfig,
    /// How the frame arrived: `squic` (encrypted QUIC), `quic`, `tcp`, `udp`,
    /// `multicast` or `control`.
    pub via: &'static str,
    /// When the frame arrived here, whole and not yet decoded.
    pub received: Instant,
    /// When it was handed over to the application, decoded (with [`InputConfig::sync`]: at
    /// its moment): from here it waits for [`Input::recv`].
    pub ready: Instant,
    /// The CPU time decoding this SpeedHQ picture took, on every thread that worked on it
    /// (to coefficients only, with [`InputConfig::coefficients`]); zero for pictures
    /// decoded otherwise. For choosing between decoders by what they cost.
    pub decode_cpu: Duration,
    /// What decoded this picture, from compressed video (H.264/HEVC/AV1): its decoder's
    /// [`decoding`](crate::codec::VideoDecoder::decoding) (`cpu`, `vaapi`,
    /// `vaapi (downloaded)`, …). `""` for SpeedHQ (decoded here, on the CPU, or on the
    /// GPU when [`gpu`](Self::gpu) holds it) and for a decoder that doesn't say.
    pub decoder: &'static str,
    /// The picture on the GPU (`gpu/1`, §E.27; [`InputConfig::gpu`]): then
    /// [`picture`](Self::picture)'s planes have their sizes and no samples. Its
    /// [`desc`](crate::gpu::GpuPicture::desc) says its depth and colours.
    #[cfg(feature = "gpu")]
    pub gpu: Option<crate::gpu::GpuPicture>,
    /// With [`InputConfig::sync`] (`sync/1`, §E.14): the moment this picture should be on
    /// screen, on this machine's monotonic clock. A display that renders to vsync itself
    /// queues it for the refresh nearest this instant (see
    /// [`SyncConfig::lead`](crate::sync::SyncConfig::lead)). `None` for unsynced inputs.
    pub present_at: Option<Instant>,
    /// The same moment as [`present_at`](Self::present_at) in microseconds since the Unix
    /// epoch, on the clock frames are stamped with: site time while this machine's site
    /// clock is usable, else the system's. For lining up with other machines. `None` for
    /// unsynced inputs.
    pub present_site_us: Option<i64>,
}

impl VideoIn {
    /// What the picture is: layout, size, depth and colours ([`rgb`](Self::rgb)): the one on
    /// the GPU's when it is there, else 16 bits when it has
    /// [`precise`](crate::shq::Picture::precise) planes or comes as coefficients to be made
    /// so ([`CoefPicture::depth`](crate::shq::CoefPicture::depth)), and 8 otherwise.
    pub fn desc(&self) -> PictureDesc {
        #[cfg(feature = "gpu")]
        if let Some(g) = &self.gpu {
            return g.desc;
        }
        let p = &self.picture;
        let (w, h) = (p.width as u32, p.height as u32);
        let asked = p.coefficients.as_ref().map(|c| c.depth);
        if p.precise.is_some() || asked == Some(Depth::Sixteen) {
            PictureDesc::sixteen(p.fourcc, w, h, self.color.bits)
        } else {
            PictureDesc::eight(p.fourcc, w, h)
        }
        .with_color(self.rgb)
    }
}

/// One H.264/HEVC access unit from an NDI|HX source, for your decoder. Delivered in
/// order starting at a keyframe. After a loss, frames are held back until the next
/// keyframe (one is requested), so your decoder never sees a broken sequence.
#[derive(Debug, Clone)]
pub struct CompressedVideo {
    /// Frame information: size, frame rate, timestamps.
    pub header: VideoHeader,
    /// H.264 or HEVC.
    pub codec: Codec,
    /// A keyframe (IDR): decoding can start here.
    pub keyframe: bool,
    /// One access unit, Annex B, ready for the decoder as is: on keyframes it always
    /// includes the parameter sets (SPS/PPS, or VPS/SPS/PPS), also from senders that send
    /// them only separately.
    pub data: Vec<u8>,
    /// The parameter sets as the sender also sent them separately, on keyframes (e.g. for
    /// a decoder that wants them up front). Usually not needed: `data` has them.
    pub extra: Vec<u8>,
    /// Presentation time, in 100 ns units.
    pub pts: i64,
    /// Decoding time, in 100 ns units.
    pub dts: i64,
    /// When it arrived here.
    pub received: Instant,
    /// With [`InputConfig::sync`] (`sync/1`, §E.14): the moment this access unit's
    /// picture should be on screen, on this machine's monotonic clock, for a hardware
    /// decoder that renders at a given time (Android's `releaseOutputBufferAtTime`).
    /// Compressed video is never held or dropped for sync (later pictures need this one
    /// to decode): a picture whose moment has passed is the decoder's to skip. `None`
    /// for unsynced inputs.
    pub present_at: Option<Instant>,
    /// The same moment in microseconds on the clock frames are stamped with (as
    /// [`VideoIn::present_site_us`]). `None` for unsynced inputs.
    pub present_site_us: Option<i64>,
}

/// Decoded audio.
#[derive(Debug, Clone)]
pub struct AudioIn {
    /// Sample rate, channel count, samples, timestamps.
    pub header: AudioHeader,
    /// Planar 32-bit float samples, one `Vec` per channel, nominally −1.0..1.0.
    pub channels: Vec<Vec<f32>>,
    /// Where the block's first sample lies on the sample timeline, and what has been added
    /// to the sound since it was taken, when the source says so (`audio-account/1`).
    pub account: Option<idn_sound::time::Account>,
    /// The round trip of the connection it came over, as last measured
    /// ([`InputStats::rtt_ms`]): sound can't have taken longer one way, so a block that is
    /// always older than that by its account was numbered by a wrong clock
    /// (`idn_sound::ends::NetIn::follow_trip`). None at all from this machine. `None`: not
    /// measured on this connection, or the source doesn't answer (`stats/1`).
    pub trip: Option<idn_sound::time::Trip>,
    /// How it arrived (as [`VideoIn::via`]).
    pub via: &'static str,
    /// When it arrived here.
    pub received: Instant,
    /// When it was read from the network, before it waited for its turn in this input: no
    /// later than [`received`](Self::received). What it is late by from then on is this
    /// machine's doing (`idn_sound::ends::NetIn::lay_here`).
    pub read: Instant,
    /// With sync, when this block's first sample should be heard, on this machine's
    /// monotonic clock (as [`VideoIn::present_at`]). `None` for unsynced inputs.
    pub present_at: Option<Instant>,
    /// The same moment on the clock frames are stamped with (as
    /// [`VideoIn::present_site_us`]). `None` for unsynced inputs.
    pub present_site_us: Option<i64>,
    /// The pool the channels' buffers came from and go back to when the block is dropped
    /// (the input's: no buffer is made per block). `None`: buffers of
    /// the block's own.
    pub(crate) home: Option<crate::samples::SamplePool>,
}

impl Drop for AudioIn {
    /// The channels' buffers back to the input's pool, for its next block.
    fn drop(&mut self) {
        if let Some(pool) = &self.home {
            for c in self.channels.drain(..) {
                pool.give_back(c);
            }
        }
    }
}

impl AudioIn {
    /// A block with buffers of its own, not synced; its account is the header's, and no
    /// round trip is known.
    pub fn new(
        header: AudioHeader,
        channels: Vec<Vec<f32>>,
        via: &'static str,
        received: Instant,
    ) -> AudioIn {
        AudioIn {
            account: header.account,
            trip: None,
            header,
            channels,
            via,
            received,
            read: received,
            present_at: None,
            present_site_us: None,
            home: None,
        }
    }

    /// As [`AudioIn::new`], the channels' buffers `pool`'s: given back to it when the
    /// block is dropped.
    pub(crate) fn pooled(
        header: AudioHeader,
        channels: Vec<Vec<f32>>,
        via: &'static str,
        received: Instant,
        pool: &crate::samples::SamplePool,
    ) -> AudioIn {
        let mut a = AudioIn::new(header, channels, via, received);
        a.home = Some(pool.clone());
        a
    }

    /// The channels taken out of the block to keep (the block is left with none). A
    /// block's channels can't be moved out of it by name: its buffers go back to the
    /// input when it is dropped, and the ones taken here simply don't.
    pub fn take_channels(&mut self) -> Vec<Vec<f32>> {
        std::mem::take(&mut self.channels)
    }

    /// The channels taken out of the block as shared buffers, to send on without a copy
    /// ([`AudioBlock::shared`](crate::api::AudioBlock::shared)): each still goes back to
    /// the input when its last holder lets go.
    pub fn share_channels(&mut self) -> Vec<crate::samples::Samples> {
        let channels = std::mem::take(&mut self.channels);
        match &self.home {
            Some(pool) => channels.into_iter().map(|c| pool.share(c)).collect(),
            None => crate::samples::Samples::share(channels),
        }
    }

    /// The source channels this block holds, in order, when the source sent only some
    /// (`channels/1`, §E.21.3); `None`: every channel of the source, in order.
    pub fn source_channels(&self) -> Option<Vec<u16>> {
        crate::ext::parse_channels_metadata(self.header.metadata.as_deref()).map(|(l, _)| l)
    }
}

/// One AAC frame from an NDI|HX source, for your decoder.
#[derive(Debug, Clone)]
pub struct CompressedAudio {
    /// Sample rate, channel count, samples, timestamps.
    pub header: AudioHeader,
    /// AudioSpecificConfig.
    pub config: Vec<u8>,
    /// One raw AAC frame.
    pub data: Vec<u8>,
    /// When it arrived here.
    pub received: Instant,
}

/// What an [`Input`] delivers, in arrival order.
// Pictures are most events: boxing them would add an allocation to each.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum InputEvent {
    /// Connection progress.
    State(ConnectionState),
    /// A decoded picture.
    Video(VideoIn),
    /// An H.264/HEVC access unit for your decoder (NDI|HX sources).
    Compressed(CompressedVideo),
    /// Decoded audio.
    Audio(AudioIn),
    /// An AAC frame for your decoder (NDI|HX sources).
    CompressedAudio(CompressedAudio),
    /// An XML message from the source: tally, PTZ capabilities, application metadata…
    Metadata {
        /// 1 for control messages, 3 for application metadata.
        kind: u16,
        /// The XML text.
        xml: String,
    },
    /// Something went wrong but the input carries on, e.g. a frame that failed to
    /// decode, or encrypted media falling back to the control connection.
    Error(String),
    /// The source sends over two networks at once ([`crate::roads`]), and how many of them
    /// this input runs on has changed: pictures and sound went on meanwhile. Each road's
    /// figures are in [`InputStats::roads`].
    Networks {
        /// 2, or 1: running on one network, the next fault on it is heard and seen.
        up: u8,
        /// Which network went or came back and why, to show or log.
        text: String,
    },
    /// Diagnostics: what was offered, which transport was chosen, retries. Usually only
    /// logged.
    Log(String),
}

/// What a block of sound counts for at least in the queue: blocks that say they hold
/// nothing are bounded too.
const LEAST_SOUND: Duration = Duration::from_micros(100);

impl InputEvent {
    /// For Metadata, Error and Log events (the ones kept within a limit): their size.
    pub(super) fn text_len(&self) -> Option<usize> {
        match self {
            InputEvent::Metadata { xml, .. } => Some(xml.len()),
            InputEvent::Error(t) | InputEvent::Log(t) => Some(t.len()),
            _ => None,
        }
    }

    pub(super) fn is_media(&self) -> bool {
        matches!(self, InputEvent::Video(_) | InputEvent::Compressed(_))
            || self.sound_len().is_some()
    }

    /// For a block of sound: how long it plays (at least [`LEAST_SOUND`]).
    pub(super) fn sound_len(&self) -> Option<Duration> {
        let h = match self {
            InputEvent::Audio(a) => &a.header,
            InputEvent::CompressedAudio(a) => &a.header,
            _ => return None,
        };
        let us = u64::from(h.samples) * 1_000_000 / u64::from(h.sample_rate.max(1));
        Some(Duration::from_micros(us).max(LEAST_SOUND))
    }
}

impl VideoIn {
    /// How long ago its source stamped it: the picture's age from the moment it was handed
    /// to the source's output (or captured, where the source stamps that), every delay on
    /// the way included. Known only while the source and this machine go by the same site
    /// clock (idn-clock.md §C.3); `None` too for a stamp over a minute old, which is no such
    /// moment.
    pub fn age(&self) -> Option<Duration> {
        crate::node::clock::stamped_ago(self.header.timestamp, self.header.metadata.as_deref())
    }
}

/// An input's pictures, stage by stage: how old they were, over about the last second, and
/// those waiting for the application ([`InputStats::pictures`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PictureFigures {
    /// Their age as they arrived ([`VideoIn::age`]): the source's own part and the
    /// network's. `None` where the source isn't on this machine's clock, or none came.
    pub arrived: Option<Age>,
    /// From their arrival until they were decoded and handed over (with sync: until their
    /// moment).
    pub ready: Option<Age>,
    /// Their age as the application took them ([`Input::recv`]).
    pub taken: Option<Age>,
    /// Decoded pictures waiting for the application now, and how long the oldest has waited.
    /// Those dropped are in [`InputStats::video_dropped`].
    pub waiting: usize,
    /// How long the oldest of those has waited.
    pub oldest: Duration,
}

/// The pictures of a source on this machine, taken from its shared memory or its GPU
/// ([`InputStats::ring`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RingFigures {
    /// Never had: written over by the source before they were copied here or while they
    /// were, or left only on its GPU where this input doesn't take them. Counted in
    /// [`InputStats::dropped`] and [`InputStats::video_dropped`] too.
    pub gone: usize,
    /// Passed over for a newer one that was there already ([`InputStats::late`] too).
    pub passed: usize,
    /// How long it takes to copy one here, over about the last ten.
    pub copy: Duration,
    /// The longest that took since the input opened, those gone meanwhile with them.
    pub copy_longest: Duration,
}

/// Counters and connection details, from [`Input::stats`]. Counters run for the life
/// of the input, across reconnects.
#[derive(Debug, Clone, Default)]
pub struct InputStats {
    /// Video frames received (decoded or compressed): an interlaced source's two fields
    /// are one, except with [`InputConfig::raw_fields`].
    pub video: usize,
    /// Video frames that failed to decode.
    pub video_errors: usize,
    /// Audio blocks received.
    pub audio: usize,
    /// Audio blocks that failed to decode.
    pub audio_errors: usize,
    /// Control and metadata messages received.
    pub metadata: usize,
    /// Times the input reconnected after losing the source.
    pub reconnects: usize,
    /// Attempts to reach the source (looking it up and connecting) that failed since it
    /// was last connected; 0 while connected. A display gives up after so many (its
    /// reconnect cap, idn-display.md §D.8).
    pub retries: usize,
    /// NDI|HX keyframes received.
    pub hx_keyframes: usize,
    /// NDI|HX keyframe requests sent to the sender (one per discarded frame, as an NDI
    /// 6.3 receiver sends them; §7.1.4). The log says why each wait started.
    pub hx_key_requests: usize,
    /// NDI|HX frames held back after a loss, until the next keyframe.
    pub hx_discarded: usize,
    /// Pictures (or fields) lost on the way: over UDP or multicast after error correction and
    /// re-sending, and messages that came but couldn't be read. NDI|HX frames held back
    /// because of them are in [`hx_discarded`](Self::hx_discarded).
    pub video_lost: usize,
    /// The same for blocks of sound.
    pub audio_lost: usize,
    /// Media events dropped because the application didn't read them in time (see
    /// [`InputConfig::queue`] and [`InputConfig::sound_queue`]), or this input didn't take
    /// them in time from a source on this machine ([`RingFigures::gone`], and blocks of sound)
    /// or from an output of the same program (blocks of sound; its pictures are in
    /// [`late`](Self::late)).
    pub dropped: usize,
    /// Of those, pictures (the rest is blocks of sound).
    pub video_dropped: usize,
    /// How old the pictures are at each stage, and those waiting now.
    pub pictures: PictureFigures,
    /// Those of a source on this machine, through its shared memory or its GPU.
    pub ring: RingFigures,
    /// Pictures not decoded because a newer one had already arrived: this machine (or
    /// this input's thread) couldn't keep up, so the input stays current instead of
    /// falling behind.
    pub late: usize,
    /// Fields of an interlaced source left out because the other field of their frame
    /// never came, or didn't match (not counted with [`InputConfig::raw_fields`]).
    pub fields_unpaired: usize,
    /// Pictures left out above [`InputConfig::picture_rate`].
    pub thinned: usize,
    /// Whole pictures asked for because a region update had no reference to apply to
    /// (`regions/1`: just joined, or a picture was lost).
    pub region_refreshes: usize,
    /// Encrypted multicast (`mcast/1`): datagrams that didn't open and messages whose
    /// signature didn't verify or that were replayed. Above zero, someone on the network
    /// is sending packets that aren't the source's.
    pub mc_rejected: usize,
    /// Encrypted multicast messages lost on the network and re-sent over the link
    /// (`mcast/1`).
    pub mc_repaired: usize,
    /// Metadata, error and log events dropped because the application didn't read them
    /// (more than 256 or 4 MB waiting).
    pub events_dropped: usize,
    /// Compressed video bytes received.
    pub video_bytes: u64,
    /// Compressed audio bytes received.
    pub audio_bytes: u64,
    /// IDN features active with the current source, e.g. `["resume/1", "secure/1"]`;
    /// empty for NDI sources.
    pub extensions: Vec<String>,
    /// Network round-trip time to the source in milliseconds (IDN sources only).
    pub rtt_ms: Option<f64>,
    /// The source's latest report on what it sends this input (IDN sources only).
    pub sender_report: Option<crate::ext::SenderReport>,
    /// The current session is encrypted ([`secure`](crate::secure)). Show a lock in the
    /// UI.
    pub encrypted: bool,
    /// The encryption uses site trust (per-device certificates, [`trust`](crate::trust))
    /// rather than the shared passphrase.
    pub site_trust: bool,
    /// The encryption is between computers linked to each other (`pair/1`, §E.28).
    pub linked: bool,
    /// Where the source's name was last found: on the site's list, or on the local network
    /// (mDNS; in a site, because its list doesn't have the name:
    /// [`InputConfig::mdns_fallback`]). `None`: not found yet, or the source was given by
    /// address.
    pub found_by: Option<FoundBy>,
    /// The session's peer, authenticated: its key's fingerprint (site trust, a linked
    /// computer, or the IDN link's peer). For a viewer that must know whom it sends its
    /// keyboard to.
    pub peer_fp: Option<String>,
    /// Encrypted, but media travels on the control connection because UDP seems blocked.
    /// Still encrypted and working; worth a warning ("allow UDP for full performance").
    pub secure_fallback: bool,
    /// The session runs over the IDN link: `open` (encrypted, not authenticated),
    /// `s1` (passphrase) or `s2` (site trust). `None` otherwise.
    pub link_mode: Option<&'static str>,
    /// Sync figures (mode, delay, clock offset, late frames), when sync is on.
    pub sync: Option<crate::sync::SyncStats>,
    /// The source's link key differs from the one it used before (mode `open`): a
    /// reinstalled machine, or another device using its name. Worth showing.
    pub key_changed: bool,
    /// Messages counted by kind and transport, e.g. `"video via quic"`, for
    /// diagnostics.
    pub via: BTreeMap<String, usize>,
    /// With a source that sends over two networks at once ([`crate::roads`]), each road of
    /// the session: whether it carries, what came first over it, what was lost on it. One
    /// alone, or one that isn't [`up`](RoadStats::up): running on one network. Empty with a
    /// source on one network as ever.
    pub roads: Vec<RoadStats>,
}

#[cfg(test)]
mod sound_pool_tests {
    use super::*;
    use crate::samples::SamplePool;

    fn header(channels: u32, samples: u32) -> AudioHeader {
        AudioHeader {
            fourcc: crate::media::FOURCC_IDF3,
            samples,
            channels,
            sample_rate: 48_000,
            timecode: 0,
            timestamp: 0,
            metadata: None,
            account: None,
        }
    }

    /// A received block's buffers are the input's pool's: decoded into them, changed in
    /// place by the program as before, back in the pool when the block is dropped, and
    /// the next block decoded into the same ones (none made per block).
    #[test]
    fn a_received_blocks_buffers_go_back_and_are_used_again() {
        let pool = SamplePool::new(8);
        let sound = vec![vec![0.25f32; 96], vec![0.0; 96], vec![-0.5; 96]];
        let h = header(3, 96);
        let payload = crate::media::idf3_encode(&sound);
        let channels = crate::media::idf3_decode_in(&h, &payload, Some(&pool)).unwrap();
        assert_eq!(channels, sound);
        assert_eq!(channels, crate::media::idf3_decode(&h, &payload).unwrap());
        let at: Vec<*const f32> = channels.iter().map(|c| c.as_ptr()).collect();
        let mut block = AudioIn::pooled(h.clone(), channels, "test", Instant::now(), &pool);
        block.channels[0][0] = 9.0; // the program's to change
        assert_eq!(pool.spare(), 0);
        drop(block);
        assert_eq!(pool.spare(), 3);
        // The next block: the same buffers, and what was left in them written over (the
        // silent channel zero again).
        let next = crate::media::idf3_decode_in(&h, &payload, Some(&pool)).unwrap();
        assert_eq!(next, sound);
        assert!(next.iter().all(|c| at.contains(&c.as_ptr())));
        assert_eq!(pool.spare(), 0);
        // As 16-bit sound too.
        let h16 = AudioHeader {
            fourcc: AudioHeader::FOWT,
            ..h
        };
        let p16 = crate::media::fowt_encode(&sound);
        drop(AudioIn::pooled(
            h16.clone(),
            next,
            "test",
            Instant::now(),
            &pool,
        ));
        let got = crate::media::fowt_decode_in(&h16, &p16, Some(&pool)).unwrap();
        assert_eq!(got, crate::media::fowt_decode(&h16, &p16).unwrap());
        assert!(got.iter().all(|c| at.contains(&c.as_ptr())));
    }

    /// Channels taken out of a block to keep are the taker's (they don't go back); sent
    /// on shared, they go back when the last holder lets go.
    #[test]
    fn channels_taken_out_are_kept_and_shared_ones_come_back() {
        let pool = SamplePool::new(8);
        let make = || {
            let ch = vec![pool.take(48), pool.take(48)];
            AudioIn::pooled(header(2, 48), ch, "test", Instant::now(), &pool)
        };
        let mut a = make();
        let kept = a.take_channels();
        drop(a);
        assert_eq!((kept.len(), pool.spare()), (2, 0));
        let mut b = make();
        let shared = b.share_channels();
        drop(b);
        let other = shared.clone();
        drop(shared);
        assert_eq!(pool.spare(), 0, "still held");
        drop(other);
        assert_eq!(pool.spare(), 2);
        // A block with buffers of its own has no pool to give them to.
        let mut own = AudioIn::new(header(1, 4), vec![vec![0.0; 4]], "test", Instant::now());
        assert_eq!(own.share_channels().len(), 1);
    }
}
