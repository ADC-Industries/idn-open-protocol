//! What an input keeps of the session it is in, and of the source it receives: one value
//! each, replaced as a whole.
//!
//! A new session is a new [`Session`]: whatever of the last one isn't named where it is
//! made ([`Session::ended`], [`Worker::replace_session`]) is gone with it. (Reset field by
//! field, a field left out was the last source's in the next one's session: a decoder a few
//! pictures behind handed over the old source's pictures as the new one's.)

use super::*;

/// One session with a source.
pub(super) struct Session {
    /// When it started: one that ends within a second or two without media was refused.
    pub(super) started: Instant,
    /// Whether it delivered any video or audio.
    pub(super) media: bool,
    // IDN extensions (§E.2–E.5).
    pub(super) ext: crate::ext::Active,
    pub(super) peer_instance: Option<String>,
    /// How the source said it is leaving (§E.4).
    pub(super) bye: Option<crate::ext::Departure>,
    /// The source's `x_idn_color`.
    pub(super) color: Option<crate::ext::ColorInfo>,
    /// The session is encrypted, and whether it offered secure QUIC.
    pub(super) secure: bool,
    pub(super) squic_offered: bool,
    pub(super) fallback_reported: bool,
    /// The sender's QUIC media connection (its address), if any.
    pub(super) quic_peer: Option<SocketAddr>,
    /// The multicast groups joined, replaced by each announcement (each one used to add
    /// another endpoint, so frames arrived several times).
    pub(super) multicast: Option<Endpoint>,
    /// The multicast announcement, to rejoin for another quality.
    pub(super) mc_announcement: Option<String>,
    /// Encrypted multicast keys from this session's link (§E.17.2).
    pub(super) mc_keys: Option<Arc<crate::mcast::Keyring>>,
    /// Encrypted multicast messages put back in order, per stream (§E.17.6).
    pub(super) mc_seq: [crate::mcast::Sequencer<Frame>; crate::mcast::STREAMS],
    /// The link, if it runs over one.
    pub(super) link: Option<crate::link::LinkClient>,
    /// How long the link has been silent.
    pub(super) quiet: Quiet,
    /// Per-frame streams: the link's late count already added to the statistics.
    pub(super) link_late_seen: u64,
    /// Mode open: the source's link key, checked once it announces its name.
    pub(super) link_peer_key: Option<String>,
    /// The source's rings of shared memory, when it is on this machine (§E.26).
    pub(super) machine: Option<MachineIn>,
    /// Counters at its start: x_idn_stats is per connection (§E.5).
    pub(super) report_base: [u64; 7],
    /// The audio channels its stream request asked for (§E.21.1): a change made before the
    /// sender's extensions were known is sent once they are.
    pub(super) channels_requested: Option<Vec<u16>>,
    /// The same for the picture size (§E.16.2): a switcher asking for full size the moment
    /// it adds an input, as the session starts.
    pub(super) size_requested: Option<(u32, u32)>,
    /// The same for the picture rate (one in N, §E.16.2).
    pub(super) every_requested: Option<u32>,
    /// The last picture handed over: its timestamp and the way it came. A picture from
    /// another way that is older goes (switching to this machine's ring, a picture still on
    /// its way over the connection came after a newer one from the ring).
    pub(super) delivered: Option<(i64, &'static str)>,
    /// An interlaced frame's first field, until its second comes (whole frames, not
    /// [`InputConfig::raw_fields`]).
    pub(super) first_field: Option<FirstField>,
    /// The newest picture that arrived while both decoding threads were busy ([`Ahead`]).
    pub(super) ahead_next: Option<(Frame, VideoHeader, &'static str, Instant)>,
    /// The source: goes on where the session only moves to the link.
    pub(super) source: Source,
}

/// A link's silence. A program that was killed says no goodbye, and nothing on the way tells
/// QUIC: the loss was noticed only by the idle timeout, 6 to 7 s later, however soon the
/// program was back. Its machine does refuse a connection to the port it listened on (TCP,
/// the link's number, §E.11.1), so a source silent for [`LINK_QUIET`] is asked there. Only
/// that refusal ends the session early: no answer (a cable out, a network away for a
/// moment) and a connection taken leave it to the idle timeout, as before.
pub(super) struct Quiet {
    /// What the link had heard at the last look, and since when no more than that.
    pub(super) heard: u64,
    since: Instant,
    /// The next look, and the next time the source may be asked.
    look: Instant,
    ask: Instant,
    /// The source is being asked: once at a time.
    pub(super) asking: Arc<AtomicBool>,
}

impl Quiet {
    pub(super) fn new(now: Instant) -> Self {
        Quiet {
            heard: 0,
            since: now,
            look: now,
            ask: now,
            asking: Arc::default(),
        }
    }

    /// Whether the source is to be asked at `now`. `heard`: what the link has heard so far
    /// (called only when a look is due).
    pub(super) fn due(&mut self, now: Instant, heard: impl FnOnce() -> u64) -> bool {
        if now < self.look {
            return false;
        }
        self.look = now + LINK_LOOK;
        let heard = heard();
        if heard != self.heard {
            (self.heard, self.since) = (heard, now);
            return false;
        }
        if now.saturating_duration_since(self.since) < LINK_QUIET
            || now < self.ask
            || self.asking.load(Ordering::Acquire)
        {
            return false;
        }
        self.ask = now + LINK_ASK;
        true
    }
}

impl Session {
    /// A session just started, with a source nothing is known of. `rate`:
    /// [`InputConfig::picture_rate`].
    pub(super) fn new(rate: Option<(u32, u32)>) -> Self {
        Session {
            started: Instant::now(),
            media: false,
            ext: Default::default(),
            peer_instance: None,
            bye: None,
            color: None,
            secure: false,
            squic_offered: false,
            fallback_reported: false,
            quic_peer: None,
            multicast: None,
            mc_announcement: None,
            mc_keys: None,
            mc_seq: Default::default(),
            link: None,
            quiet: Quiet::new(Instant::now()),
            link_late_seen: 0,
            link_peer_key: None,
            machine: None,
            report_base: [0; 7],
            channels_requested: None,
            size_requested: None,
            every_requested: None,
            delivered: None,
            first_field: None,
            ahead_next: None,
            source: Source::new(rate),
        }
    }

    /// What stays of this session as it ends, until the next one starts: what the loss is
    /// judged by (when it started, whether media came, the extensions and the source's
    /// goodbye, §E.4), and what the monitoring says was last received.
    pub(super) fn ended(&mut self, rate: Option<(u32, u32)>) -> Self {
        let source = Source {
            last_video: self.source.last_video.take(),
            last_audio: self.source.last_audio.take(),
            last_via: self.source.last_via,
            ..Source::new(rate)
        };
        Session {
            started: self.started,
            media: self.media,
            ext: std::mem::take(&mut self.ext),
            bye: self.bye.take(),
            source,
            ..Session::new(rate)
        }
    }
}

/// The source received: its pictures and sound on their way through the decoders. Replaced
/// as its session ends and as a route names another ([`Worker::forget_source`]).
pub(super) struct Source {
    /// The open video decoder, if compressed video is being decoded (§E.18.4).
    pub(super) decoder: Option<(Codec, Box<dyn crate::codec::VideoDecoder>)>,
    /// How decoding its compressed video went, over the decoders opened for it.
    pub(super) decoding: crate::codec::Decoding,
    /// Headers of access units given to the decoder, until their pictures come out.
    pub(super) codec_meta: VecDeque<(i64, VideoHeader, &'static str, Instant)>,
    /// Range and matrix the decoder reported for the compressed picture about to be
    /// shown (taken by `show`), and the last pair logged.
    pub(super) dec_color: Option<(Option<bool>, Option<&'static str>)>,
    pub(super) dec_color_logged: Option<(Option<bool>, Option<&'static str>)>,
    /// A keyframe is needed first (a new decoder starts on one).
    pub(super) hx_need_key: bool,
    /// Why the input is waiting for a keyframe; logged with the first request it sends.
    pub(super) hx_wait: Option<&'static str>,
    /// Decoding time since the last report, and the pictures it was for.
    pub(super) dec_time: f64,
    pub(super) dec_n: u64,
    /// The CPU time of the picture being handed over ([`VideoIn::decode_cpu`]).
    pub(super) decode_cpu: Duration,
    /// What decoded the picture being handed over ([`VideoIn::decoder`]).
    pub(super) next_decoder: &'static str,
    /// The picture being handed over, on the GPU ([`VideoIn::gpu`]).
    #[cfg(feature = "gpu")]
    pub(super) next_gpu: Option<crate::gpu::GpuPicture>,
    /// It announced `regions/1` (§E.15).
    pub(super) regions_peer: bool,
    /// The picture region updates apply to: the last one handed over (§E.15.4).
    pub(super) reference: Option<Picture>,
    /// When a whole picture was last asked for.
    pub(super) refresh_asked: Option<Instant>,
    /// It has shown more than 8 bits or an HDR transfer: with [`InputConfig::precise`] its
    /// pictures are decoded precisely (samples), others still as coefficients where asked
    /// (an HDR switcher keeps ordinary cameras on the GPU).
    pub(super) hdr_seen: bool,
    /// It is in `precise_hdr`'s transfer.
    pub(super) hdr_match: bool,
    /// The last first field was skipped as late: skip its second field too.
    pub(super) skip_second_field: bool,
    /// With [`InputConfig::picture_rate`]: the SpeedHQ pictures decoded.
    pub(super) thin: Option<crate::thin::Thin>,
    /// The open AAC decoder and its AudioSpecificConfig (§E.19.2).
    pub(super) aac: crate::codec::AacIn,
    /// The last picture's and block's headers, and the way media came last.
    pub(super) last_video: Option<VideoHeader>,
    pub(super) last_audio: Option<AudioHeader>,
    pub(super) last_via: &'static str,
}

impl Source {
    pub(super) fn new(rate: Option<(u32, u32)>) -> Self {
        Source {
            decoder: None,
            decoding: Default::default(),
            codec_meta: VecDeque::new(),
            dec_color: None,
            dec_color_logged: None,
            hx_need_key: true,
            hx_wait: Some(HX_WAIT_NEW),
            dec_time: 0.0,
            dec_n: 0,
            decode_cpu: Duration::ZERO,
            next_decoder: "",
            #[cfg(feature = "gpu")]
            next_gpu: None,
            regions_peer: false,
            reference: None,
            refresh_asked: None,
            hdr_seen: false,
            hdr_match: false,
            skip_second_field: false,
            thin: rate.and_then(crate::thin::Thin::new),
            aac: Default::default(),
            last_video: None,
            last_audio: None,
            last_via: "inline",
        }
    }
}

impl Worker {
    /// Puts `next` in place of the session: the one place a session is replaced. The last
    /// one's link, groups, rings and decoder go with it. `same_source`: it only moves to the
    /// link, so what is kept of the source goes on. Before the session number moves on
    /// (see [`Self::link_sink`]).
    pub(super) fn replace_session(&mut self, mut next: Session, same_source: bool) {
        // Media its link still hands over belongs to no session.
        if let Some(l) = &self.session.link {
            l.ended.store(true, Ordering::Release);
        }
        // Said to the next one, for its resume (§E.4).
        if let Some(i) = self.session.peer_instance.take() {
            self.finding.resume_from = Some(i);
        }
        if same_source {
            std::mem::swap(&mut next.source, &mut self.session.source);
        }
        self.session = next;
        if let Some(s) = &mut self.sync {
            s.new_session(same_source);
        }
    }

    /// Lets go of what is kept of the source, as another follows: its decoder with the
    /// pictures still in it, and how late its pictures were.
    pub(super) fn forget_source(&mut self) {
        self.session.source = Source::new(self.cfg.picture_rate);
        if let Some(s) = &mut self.sync {
            s.forget_lateness();
        }
    }
}
