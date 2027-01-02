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
    /// How it goes with them since.
    pub(super) mc_joined: Option<multicast::Joined>,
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
    /// Those of the smaller picture asked for: the ones its pictures come from, and while
    /// that changes, the newest offered.
    pub(super) small: Vec<MachineIn>,
    /// The connection's round trip as last measured (`stats/1`): it goes with every block
    /// of sound ([`AudioIn::trip`]).
    pub(super) trip: Option<Trip>,
    /// Counters at its start: x_idn_stats is per connection (§E.5).
    pub(super) report_base: [u64; 8],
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
    /// Since when such pictures have gone with none handed over ([`OVERTAKEN`]).
    pub(super) overtaken: Option<Instant>,
    /// An interlaced frame's first field, until its second comes (whole frames, not
    /// [`InputConfig::raw_fields`]).
    pub(super) first_field: Option<FirstField>,
    /// The newest picture that arrived while both decoding threads were busy ([`Ahead`]).
    pub(super) ahead_next: Option<(Frame, VideoHeader, &'static str, Instant)>,
    /// The second road to a source that sends over two networks at once.
    pub(super) roads: roads::Roads,
    /// The source: goes on where the session only moves to the link.
    pub(super) source: Source,
}

/// How long a link's silence is borne.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Patience {
    /// Silent this long, the source is spoken to.
    pub(super) ask: Duration,
    /// Silent this long although spoken to, it is lost.
    pub(super) gone: Duration,
}

impl Patience {
    /// As `IDN_SOURCE_ASK_MS` and `IDN_SOURCE_GONE_MS` say.
    pub(super) fn set() -> Self {
        let value = idn_common::switches::value;
        Self::from(
            value("IDN_SOURCE_ASK_MS").as_deref(),
            value("IDN_SOURCE_GONE_MS").as_deref(),
        )
    }

    /// From the settings' texts (milliseconds), each held to its range. `gone` is at most the
    /// link's own idle timeout (6 s), and leaves time for an answer after `ask`.
    pub(super) fn from(ask: Option<&str>, gone: Option<&str>) -> Self {
        let ms = |v: Option<&str>, default: u64, least: u64, most: u64| {
            let set = v.and_then(|v| v.trim().parse().ok());
            Duration::from_millis(set.unwrap_or(default).clamp(least, most))
        };
        let ask = ms(ask, 500, 100, 2000);
        Patience {
            ask,
            gone: ms(gone, 3000, 1000, 6000).max(ask + LINK_ANSWER * 2),
        }
    }
}

/// What a link's silence calls for now ([`Quiet::turn`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    /// Nothing.
    Wait,
    /// The source is heard again after it was spoken to.
    Heard,
    /// Send it something on the link: a source that lives acknowledges it at once.
    Say,
    /// It didn't: ask its port.
    Ask,
    /// Another run of its program has just announced it: this one is gone.
    Restarted,
    /// It has been silent for [`Patience::gone`].
    Gone,
}

/// What the source's port says on TCP while the session runs over the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AtPort {
    /// The run of the program the session is with answers there.
    Same,
    /// Another run answers.
    Another,
    /// Nothing listens there.
    Refused,
}

/// A link's silence. A program that was killed says no goodbye, and nothing on the way tells
/// QUIC: the loss was noticed only by the idle timeout, 6 to 7 s later, however soon the
/// program was back. Silence alone proves nothing (a still picture sent now and then leaves
/// a second between two keep-alives), so the source is first sent something: one that lives
/// is heard within a round trip, however little it sends. One that isn't is asked at its port
/// (TCP, the link's number, §E.11.1): refused, or answered by another run of the program, it
/// is gone, if that port has answered for it before. So it is when another run announces it
/// that wasn't announced until then, unless its port still answers for it. With none of these
/// (a cable out, a machine that is down) it is lost after [`Patience::gone`].
pub(super) struct Quiet {
    patience: Patience,
    /// What the link had heard at the last look, and since when no more than that.
    pub(super) heard: u64,
    since: Instant,
    /// When the source was first spoken to in this silence.
    said: Option<Instant>,
    /// The next look, the next time it is spoken to again, and the next time its port may be
    /// asked.
    look: Instant,
    say: Instant,
    ask: Instant,
    /// The port is being asked: once at a time.
    pub(super) asking: Arc<AtomicBool>,
    /// The port was asked in this session.
    pub(super) checked: bool,
    /// In this silence, the port answered for the run the session is with.
    lives: bool,
    /// When another run's announcement came in this silence. It says that the network carries
    /// again too: the source is spoken to once more, and has its time to answer.
    told: Option<Instant>,
}

impl Quiet {
    pub(super) fn new(now: Instant, patience: Patience) -> Self {
        Quiet {
            patience,
            heard: 0,
            since: now,
            said: None,
            look: now,
            say: now,
            ask: now,
            asking: Arc::default(),
            checked: false,
            lives: false,
            told: None,
        }
    }

    /// The link hasn't been heard since the source was spoken to in this silence.
    pub(super) fn silent(&self) -> bool {
        self.said.is_some()
    }

    /// The source's port has just answered for the run the session is with.
    pub(super) fn answered(&mut self) {
        self.lives = self.said.is_some();
    }

    /// What is to be done at `now`. `restarted`: another run of the source's program has just
    /// announced it. `heard`: what the link has heard so far, and its round trip (called only
    /// when a look is due).
    pub(super) fn turn(
        &mut self,
        now: Instant,
        restarted: bool,
        heard: impl FnOnce() -> (u64, Duration),
    ) -> Turn {
        if now < self.look {
            return Turn::Wait;
        }
        self.look = now + LINK_LOOK;
        let (heard, trip) = heard();
        if heard != self.heard {
            (self.heard, self.since) = (heard, now);
            (self.lives, self.told) = (false, None);
            return if self.said.take().is_some() {
                Turn::Heard
            } else {
                Turn::Wait
            };
        }
        let silent = now.saturating_duration_since(self.since);
        let Some(said) = self.said else {
            if silent < self.patience.ask {
                return Turn::Wait;
            }
            (self.said, self.say) = (Some(now), now + LINK_SAY);
            return Turn::Say;
        };
        let answer = trip.saturating_mul(3).clamp(LINK_ANSWER, LINK_ANSWER_MOST);
        if restarted && !self.lives {
            match self.told {
                None => {
                    (self.told, self.say) = (Some(now), now + LINK_SAY);
                    return Turn::Say;
                }
                Some(t) if now.saturating_duration_since(t) >= answer => return Turn::Restarted,
                Some(_) => {}
            }
        }
        if now.saturating_duration_since(said) >= answer {
            if silent >= self.patience.gone {
                return Turn::Gone;
            }
            if now >= self.ask && !self.asking.load(Ordering::Acquire) {
                self.ask = now + LINK_ASK;
                return Turn::Ask;
            }
        }
        if now >= self.say {
            self.say = now + LINK_SAY;
            return Turn::Say;
        }
        Turn::Wait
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
            mc_joined: None,
            mc_announcement: None,
            mc_keys: None,
            mc_seq: Default::default(),
            link: None,
            quiet: Quiet::new(Instant::now(), Patience::set()),
            link_late_seen: 0,
            link_peer_key: None,
            machine: None,
            small: Vec::new(),
            trip: None,
            report_base: [0; 8],
            channels_requested: None,
            size_requested: None,
            every_requested: None,
            delivered: None,
            overtaken: None,
            first_field: None,
            ahead_next: None,
            roads: roads::Roads::new(),
            source: Source::new(rate),
        }
    }

    /// The rings taken `epoch`-th, while they are had.
    pub(super) fn rings(&self, epoch: u64) -> Option<&MachineIn> {
        let mut all = self.machine.iter().chain(&self.small);
        all.find(|m| m.epoch == epoch)
    }

    /// As [`rings`](Self::rings), to change.
    pub(super) fn rings_mut(&mut self, epoch: u64) -> Option<&mut MachineIn> {
        let mut all = self.machine.iter_mut().chain(&mut self.small);
        all.find(|m| m.epoch == epoch)
    }

    /// The rings `e` (a message of the source's) is about, by their generation.
    pub(super) fn rings_named(&self, e: &control::Element) -> Option<&MachineIn> {
        let mut all = self.machine.iter().chain(&self.small);
        all.find(|m| Some(m.generation.as_str()) == e.attr("gen"))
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

/// What a decoder says of a compressed picture's colours, as [`crate::codec::Decoded`] has
/// them, and whether it has more than 8 bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct DecColor {
    pub(super) full_range: Option<bool>,
    pub(super) matrix: Option<&'static str>,
    pub(super) transfer: Option<crate::color::Transfer>,
    pub(super) primaries: Option<crate::color::Primaries>,
    /// Its samples have 16 bits.
    pub(super) deep: bool,
}

impl DecColor {
    /// Its transfer and primaries in the network's words: BT.709 SDR's where it says none.
    pub(super) fn words(&self) -> crate::ext::ColorInfo {
        crate::ext::ColorInfo::from_config(&ColorConfig {
            transfer: self.transfer.unwrap_or_default(),
            primaries: self.primaries.unwrap_or_default(),
            ..Default::default()
        })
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
    /// What the decoder reported of the compressed picture about to be shown (taken by
    /// `show`), and the last report logged.
    pub(super) dec_color: Option<DecColor>,
    pub(super) dec_color_logged: Option<DecColor>,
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
        if let Some(conn) = self.session.roads.end()
            && let Some(c) = self.conns.remove(&conn)
        {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
        *self.queue.roads.lock_ok() = None;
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
