//! An input's settings: the transports it may use and [`InputConfig`].

use super::*;

/// Ways the source may send media. The source picks one of those offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// The IDN link (`link/1`): with IDN sources, one QUIC connection for everything,
    /// always encrypted. Other sources ignore it. On by default.
    Link,
    /// QUIC over UDP: the default and usually best choice.
    Quic,
    /// Several TCP connections, for networks that block UDP.
    Tcp,
    /// Plain UDP with error correction.
    Udp,
    /// Multicast: one stream shared by all receivers, if the source enables it and the
    /// network supports it.
    Multicast,
}

/// Settings for [`Input::open`]. Start from [`InputConfig::new`] and change what you
/// need.
#[derive(Debug, Clone)]
pub struct InputConfig {
    /// What to receive: a full source name `HOST (name)` as listed by
    /// [`discovery`](crate::discovery), or an address `ip:port` / `host:port` (an `ip`
    /// alone means port 5961).
    pub source: String,
    /// This receiver's name as the source sees it (the full name is `HOST (name)`).
    /// Default: `receiver`.
    pub receiver_name: String,
    /// Media transports to offer, in no particular order. Default: the IDN link and
    /// QUIC. Empty: media on the control connection (TCP), which works through any
    /// firewall that allows the connection at all.
    pub transports: Vec<Transport>,
    /// Local UDP port for QUIC media. 0 (the default) picks any free port; set one if a
    /// firewall must allow it.
    pub quic_port: u16,
    /// Ask for the source's low-bandwidth stream (about 640 pixels wide), e.g. for
    /// multiviewer tiles. Can be changed later with [`Input::set_low_bandwidth`].
    pub low_bandwidth: bool,
    /// Ask for the older SpeedHQ format. Only for testing very old senders.
    pub legacy: bool,
    /// Look names up with this Discovery Server (`host` or `host:port`) instead of mDNS.
    /// `None` (the default): the IDN Node's when `secure` has its membership, asked for at
    /// each look (it may change, come or go while the input runs), else mDNS. While the server
    /// doesn't answer, a source is tried where this process last reached it. A name it answers
    /// it doesn't have: see [`mdns_fallback`](Self::mdns_fallback).
    pub discovery_server: Option<String>,
    /// Look for a name the Discovery Server doesn't have on the local network (mDNS), e.g. a
    /// camera that only announces itself there. The server is always asked first: a name it has,
    /// or had since the program started, is never taken from the network, nor is one while the
    /// server doesn't answer (unless this input found it on the network before). A source found
    /// so is a stranger to the site: it is offered no site certificate, passphrase or linked
    /// computer's key, and no IDN link with [`secure`](Self::secure) set, so it comes
    /// unencrypted, and what `secure` refuses it still refuses ("require encryption", a name
    /// that was encrypted before, an IDN source that isn't the site's). A source the server
    /// names later is taken from it at the next look-up; a connection that runs isn't moved.
    /// [`InputStats::found_by`] says where the source was found. Keep a clone to change it
    /// while the input runs ([`MdnsFallback::set`]). Default: on (`IDN_MDNS_FALLBACK=off`:
    /// off, for every program that doesn't say).
    pub mdns_fallback: MdnsFallback,
    /// The IPv4 address of the network interface to use for discovery and multicast.
    /// `None`: all interfaces.
    pub interface: Option<Ipv4Addr>,
    /// Keep trying while the source is missing or after it goes away (every 2 s, faster
    /// right after an IDN source restarts, and at once when it is announced again).
    /// Default: on.
    pub reconnect: bool,
    /// Also convert decoded pictures to RGBA ([`VideoIn::rgba`]) with this alpha
    /// convention. `None` (the default): Y'CbCr planes only, e.g. for converting on the
    /// GPU.
    pub rgba: Option<AlphaMode>,
    /// How Y'CbCr is converted to RGBA when `rgba` is set, where the source doesn't say:
    /// what a source announces wins (range and alpha convention from IDN sources, the
    /// matrix from `ndi_color_info`, e.g. BT.2020). The default matches NDI. The transfer
    /// function (PQ, HLG) is not converted; [`VideoIn::color`] reports it.
    pub color: ColorConfig,
    /// How many pictures and compressed video frames may wait unread. When the application
    /// falls behind, the oldest are dropped ([`InputStats::dropped`]); state events are
    /// never dropped. Sound has a bound of its own ([`sound_queue`](Self::sound_queue)).
    /// Default: 8.
    pub queue: usize,
    /// How long a decoded picture may wait unread: when another comes, those that have
    /// waited this long are dropped, oldest first, few as they may be, so that an
    /// application that is behind goes on with current pictures ([`InputStats::dropped`]).
    /// The newest always stays. Compressed frames, which later ones need, are bounded by
    /// [`queue`](Self::queue) alone, and so is everything with
    /// [`keep_media`](Self::keep_media). Zero: no limit by time. Default: 250 ms.
    pub queue_wait: Duration,
    /// How much sound may wait unread, by the time it plays: a burst after a hold-up (on
    /// the network, or of the application's thread) comes whole, and the application's
    /// own buffer judges what of it is too old. Past this the oldest blocks are dropped
    /// ([`InputStats::dropped`] less [`InputStats::video_dropped`]). Default: 500 ms.
    pub sound_queue: Duration,
    /// For writing what comes to a file: sound and compressed media are never dropped
    /// when the application falls behind (the queue grows instead), and
    /// [`queue`](Self::queue) bounds only the decoded pictures waiting (past it the oldest
    /// picture is dropped, so a writer that stays behind can't fill the memory). A file
    /// keeps every block of sound, and with them its timing. Off (the default): live
    /// consumers stay current, the oldest pictures and sound dropped.
    pub keep_media: bool,
    /// Skip decoding a picture when a newer one has already arrived, so that on an
    /// overloaded machine the input shows current pictures at a lower rate instead of
    /// falling behind ([`InputStats::late`]). Turn it off to decode every frame, e.g. for
    /// recording. (Those of a source on this machine that reach this input through shared
    /// memory are passed over all the same once one was written over before it was copied.)
    /// Default: on.
    pub skip_late: bool,
    /// The most pictures a second this input hands over, (numerator, denominator): of a
    /// source at twice that or more, every second picture (or third, …) is left out, which
    /// ones by the pictures' own times (every receiver of the source at that rate keeps
    /// the same ones, [`crate::thin`]), before decoding (SpeedHQ, taken in-process) or
    /// after it (compressed video, by
    /// decoders that do so: `idn-ffmpeg`'s `Ffmpeg::with_picture_rate`), counted in
    /// [`InputStats::thinned`]. For a program at one rate (a switcher's 2160p30 program
    /// and a 4K60 camera). `None` (the default): every picture.
    pub picture_rate: Option<(u32, u32)>,
    /// Ask IDN sources for bit-exact float audio instead of the standard compressed
    /// audio. NDI sources ignore the request. Default: on (every IDN
    /// receiver lossless): about 3 Mbit/s for stereo instead of 1.5, for every channel the
    /// receiver takes (all of them unless [`audio_channels`](Self::audio_channels) says).
    /// Not asked for by a preview (`low_bandwidth` or `picture_every`), nor on multicast,
    /// which carries the standard audio to everyone.
    pub lossless_audio: bool,
    /// Encryption with IDN sources that share the site passphrase; see
    /// [`secure`](crate::secure). `None` (the default) is off.
    pub secure: Option<crate::secure::SecureConfig>,
    /// Also reconstruct pictures with 3 extra fraction bits ([`Picture::precise`]), for
    /// 10-bit or HDR output. Costs some decode time. IDN sources are told
    /// (`x_idn_precise`): one on this machine puts its 16-bit planes in shared memory only
    /// for receivers that ask for them, the others take the 8-bit ones. Compressed video of
    /// more than 8 bits keeps its depth where the decoder can
    /// ([`VideoDecoder::keep_depth`](crate::codec::VideoDecoder::keep_depth)): in
    /// [`Picture::precise`] too, or, with an application's GPU given, in a picture there of 16
    /// bits a sample (look at its description's depth). Default: off.
    pub precise: bool,
    /// [`precise`](Self::precise) only for a source in this HDR transfer (an HDR
    /// program's inputs: its other sources are lifted from 8 bits anyway, and stay as
    /// coefficients for the GPU, decoded at half size where asked). The transfer is the one
    /// the source says, or, where it says nothing of colour, its compressed video: known from
    /// the first picture on, which comes in 8 bits. Default: `None`.
    pub precise_hdr: Option<crate::color::Transfer>,
    /// The application needs no 8-bit samples of a picture it gets in
    /// [`Picture::precise`]: one from compressed video then comes with its
    /// [`planes`](Picture::planes) saying their sizes and no samples, which saves rounding
    /// them. (With [`rgba`](Self::rgba) they are made for it, and are there.) SpeedHQ and
    /// pictures from this machine's memory have both either way. Off (the default): both,
    /// always.
    pub precise_only: bool,
    /// Deliver SpeedHQ 4:2:2 and 4:2:0 pictures (with or without alpha, progressive,
    /// full size) as dequantised coefficients ([`Picture::coefficients`], `planes` empty)
    /// instead of samples, for an application that reconstructs them on the GPU (the
    /// switcher, the OBS plugin):
    /// the CPU then only reads the bitstream, 36–42% of a 2160p picture's decode saved.
    /// Pictures that can't (other layouts, fields, half size, [`precise`] from a source
    /// above 8 bits or HDR, regions, RGBA output) come as samples. Default: off.
    ///
    /// With [`precise_coefficients`](Self::precise_coefficients) those above 8 bits too.
    ///
    /// [`precise`]: InputConfig::precise
    pub coefficients: bool,
    /// With [`coefficients`](Self::coefficients): the pictures wanted above 8 bits
    /// ([`precise`](Self::precise) from a source above 8 bits or HDR,
    /// [`precise_hdr`](Self::precise_hdr)) come as coefficients too, their
    /// [`depth`](crate::shq::CoefPicture::depth) 16 bits, for an application that takes
    /// 16-bit pictures on its GPU: `idn-shq-gpu` then makes them so. Off (the default): as
    /// samples, [`Picture::precise`].
    pub precise_coefficients: bool,
    /// With a Discovery Server ([`discovery_server`](InputConfig::discovery_server)): report
    /// this input's live status there (source, frames per second, drops, encryption) for site-wide
    /// monitoring with [`Monitor`](crate::discovery::Monitor). It can't be switched to
    /// another source remotely. Default: on.
    pub monitoring: bool,
    /// When the source is an output of this same process (`127.0.0.1:PORT`): take its
    /// pictures and sound as they are, with no encode, connection or decode (a switcher
    /// playing a file). What this input would ask the output for is applied here
    /// ([`receive_video`](Self::receive_video), [`max_size`](Self::max_size),
    /// [`picture_every`](Self::picture_every), [`picture_rate`](Self::picture_rate),
    /// [`audio_channels`](Self::audio_channels), and [`accept_420`](Self::accept_420),
    /// which the output counts); tally and metadata go nowhere, and RGBA isn't made. An
    /// output that closes is taken again when it is back at that address (with
    /// [`reconnect`](Self::reconnect)); if another program's source answers there, that one
    /// is received over the network.
    /// Default: off (receive over the network, as from any other source).
    pub local: bool,
    /// The largest picture this input decodes; larger ones are rejected unread
    /// ([`InputStats::video_errors`]). A picture's size is the sender's claim, and a few
    /// bytes can claim a huge one: each costs its full size in memory and decode time.
    /// Default: 4096 × 4096, at most 4096 × 2160 pixels (DCI 4K, either orientation).
    pub max_picture: shq::Limits,
    /// This device's key and the keys of sources seen before, for the IDN link
    /// ([`Transport::Link`]). `None` (the default): [`LinkConfig::default`].
    ///
    /// [`LinkConfig::default`]: crate::link::LinkConfig::default
    pub link: Option<crate::link::LinkConfig>,
    /// One stream per video frame on IDN links (`frames/1`): a frame that can no longer
    /// arrive in time is abandoned instead of delaying the next ones, which helps most on
    /// Wi-Fi. Used when the source has it on too. Default: off.
    pub frame_streams: bool,
    /// Frame-accurate presentation with other displays of a sync group (`sync/1`): each
    /// frame is handed over at its presentation time, the same moment on every display
    /// of the group. `None` (the default): off, frames are handed over on arrival. See
    /// [`sync`](crate::sync).
    pub sync: Option<crate::sync::SyncConfig>,
    /// The largest picture this input needs, (width, height): IDN sources scale to fit
    /// inside it (`adapt/1`), saving bandwidth and decoding, e.g. for a multiviewer tile.
    /// Pictures still twice its size or more (NDI sources, which can't scale, e.g. a 4K
    /// camera on a 1080p screen) are decoded at half size: about two thirds of the CPU
    /// time on camera-like content (every coefficient is still read), and a quarter of
    /// the samples to convert and hand over. Change it later with [`Input::set_max_size`]. `None` (the default):
    /// full size.
    pub max_size: Option<(u32, u32)>,
    /// One picture in this many is enough (`adapt/1`'s `x_idn_every`, 2 to 600): IDN
    /// sources send no others, nor make them (a preview's picture every few seconds).
    /// NDI sources ignore it. `None` (the default): every picture.
    pub picture_every: Option<u32>,
    /// A video decoder for compressed video (`codec/1`, and NDI|HX sources): H.264,
    /// HEVC or AV1 is then handed over as pictures, like SpeedHQ. With
    /// [`CodecUse::Prefer`](crate::codec::CodecUse) or `Allow`, IDN sources are asked for
    /// it. `None` (the default): compressed video is handed over as
    /// [`InputEvent::Compressed`]. See [`codec`](crate::codec).
    pub codec: Option<crate::codec::CodecInput>,
    /// Changed regions only (`regions/1`): an IDN source with the option on sends only
    /// the parts of each picture that changed (a static slide costs almost nothing).
    /// Pictures are handed over whole as usual. Default: off.
    pub regions: bool,
    /// Hand an interlaced source's fields over one by one, as they come: each picture half
    /// the frame's height, [`VideoHeader::field_id`] 1 (the even lines) then 2 (the odd
    /// lines, with no metadata, so no colours of its own), for a program that passes
    /// fields on or combines them itself ([`weave_fields`]). Off (the default): whole
    /// frames, the two fields woven, with the first one's times, colours and metadata,
    /// and [`VideoHeader::interlaced`] true; a field whose other one never came is left
    /// out ([`InputStats::fields_unpaired`]). An output taken in-process
    /// ([`local`](Self::local)) gives whole frames either way.
    pub raw_fields: bool,
    /// Decode two SpeedHQ pictures at once (each also split across the worker pool, see
    /// [`set_worker_threads`](crate::set_worker_threads)), so that an input keeps up with
    /// 4K at 50 or 60 frames a second where one picture takes longer than a frame
    /// interval to decode. Pictures are still handed over in order. Off: one at a time,
    /// late pictures skipped instead ([`skip_late`](InputConfig::skip_late)). Change it
    /// later with [`Input::set_parallel_decode`]. `None` (the default): the machine's
    /// setting in the IDN Node ([`crate::node::video`]) when the input opens, else on.
    pub parallel_decode: Option<bool>,
    /// Ask for video. Off: sound and metadata only, for an input that only plays sound
    /// (the source sends no pictures). Default: on.
    pub receive_video: bool,
    /// Take a source on this machine's pictures through its shared memory (`machine/2`,
    /// §E.26) when it offers it. Off: over the connection, as from another machine (to
    /// measure a transport here). Default: on (`IDN_MACHINE=off` turns it off for the
    /// whole program).
    pub machine: bool,
    /// This application's GPU (its wgpu device): a source on this machine on the same GPU
    /// that has its pictures there hands them over GPU to GPU (`gpu/1`, §E.27), and
    /// [`VideoIn::gpu`] has them, with no samples in [`VideoIn::picture`]'s planes. For an
    /// application that draws on the GPU. Default: none.
    #[cfg(feature = "gpu")]
    pub gpu: Option<crate::gpu::GpuHandIn>,
    /// The source's audio channels to receive, numbered from 0, in this order
    /// (`channels/1`, §E.21): IDN sources send only those, NDI sources everything, so
    /// see [`AudioIn::source_channels`] for what a block holds. `None` (the default):
    /// every channel; an empty list: no sound. Change it later with
    /// [`Input::set_audio_channels`].
    pub audio_channels: Option<Vec<u16>>,
    /// What kind of receiver this is (§A.16), told to IDN sources in this receiver's
    /// health reports so that an output can list who listens
    /// ([`Output::listeners`](crate::api::Output::listeners)). Inputs a
    /// [`Router`](crate::node::routing::Router) opens carry its receiver's kind. `None`
    /// (the default): not said.
    pub kind: Option<crate::node::routing::ReceiverKind>,
    /// Take part in `identify/1` (§E.29): the application handles the source's requests
    /// that this input identify itself ([`Input::take_identify`]: a lamp, its screen, a
    /// beep), and may ask the source ([`Input::identify`]). Announced only when on, so
    /// that a source never asks an input that would do nothing; off, [`Input::identify`]
    /// says [`Unsupported`](crate::ext::IdentifyError::Unsupported). Default: off.
    pub identify: bool,
    /// Say to IDN sources that this input takes 4:2:0 pictures (`x_idn_420="1"`,
    /// §E.16.4): a source whose pictures are 4:2:0 (a video switcher composing in 4:2:0)
    /// may then send them so (SpeedHQ SHQ0, or 4:2:0 in this machine's shared memory)
    /// instead of making 4:2:2 for this input. Pictures are handed over in the layout
    /// they came in ([`Picture::fourcc`](crate::shq::Picture::fourcc)), as from any NDI
    /// source that sends 4:2:0. Off: only for an application that can't take a 4:2:0
    /// layout. Default: on.
    pub accept_420: bool,
    /// Take an IDN source that sends over two networks at once ([`crate::roads`]) over
    /// both: whichever copy of a picture or a block of sound is there first is used, and one
    /// network going is neither seen nor heard. The source's side asks for it
    /// ([`OutputConfig::networks`](crate::api::OutputConfig::networks)); it takes the IDN
    /// link ([`Transport::Link`]). Not for one picture in N
    /// ([`picture_every`](Self::picture_every)) or on multicast. Off: always over one.
    /// Default: on.
    pub two_networks: bool,
}

impl InputConfig {
    /// The Discovery Server names are looked up with, now: its own, else the IDN Node's as
    /// it is at this moment; `None`: mDNS.
    pub(super) fn list_now(&self) -> Option<String> {
        let node = || {
            crate::discovery::node_address(self.secure.as_ref())?
                .get()
                .0
        };
        self.discovery_server.clone().or_else(node)
    }

    /// Whether this input may want pictures above 8 bits: what it tells an IDN source
    /// (`x_idn_precise`, §E.7).
    pub(crate) fn wants_precise(&self) -> bool {
        self.precise || self.precise_hdr.is_some()
    }

    /// The deepest compressed video this input decodes, for what it tells an IDN source
    /// (`x_idn_codec_bits`): [`Depth::Sixteen`] for 10 bits, in every codec it asks for that
    /// has them (HEVC, AV1). One that hands compressed video on undecoded can't say for
    /// whoever decodes it: 8 bits.
    ///
    /// [`Depth::Sixteen`]: crate::picture::Depth::Sixteen
    pub(crate) fn codec_depth(&self) -> crate::picture::Depth {
        use crate::codec::Codec;
        let Some(c) = self.codec.as_ref().filter(|c| !c.pass_through) else {
            return crate::picture::Depth::Eight;
        };
        let mut deep = c.wanted();
        deep.retain(|&k| k != Codec::H264);
        if !deep.is_empty() && deep.iter().all(|&k| c.decoder.decodes_ten_bits(k)) {
            crate::picture::Depth::Sixteen
        } else {
            crate::picture::Depth::Eight
        }
    }

    /// Whether to ask for lossless sound (`audio-f32`): as
    /// [`lossless_audio`](Self::lossless_audio) says, except for a preview (the
    /// low-bandwidth stream, or a picture now and then: the multiview's tiles, the IDN
    /// Remote's thumbnails), whose sound is thrown away or only metered.
    pub(crate) fn wants_lossless(&self) -> bool {
        self.lossless_audio && !self.low_bandwidth && self.picture_every.is_none()
    }

    /// Fills in what the site sets for this input (`options/1`, §E.20): `link.enabled`,
    /// `frames.enabled`,
    /// `regions.enabled`, `codec.use` / `codec.prefer` (when a decoder is configured),
    /// `sync.group` / `sync.delay`. Call it first, then set the user's own values: local
    /// wins. `secure.require` is followed live by the input itself
    /// ([`SecureConfig::requires`](crate::secure::SecureConfig::requires)), for the
    /// input named by its receiver name.
    pub fn apply_site(&mut self, site: &crate::trust::Resolved) {
        // The link is used when it is among the transports (`link` only holds its
        // settings), so the site's switch acts on the list.
        match site.bool("link.enabled") {
            Some(true) => {
                if !self.transports.contains(&Transport::Link) {
                    self.transports.insert(0, Transport::Link);
                }
                if self.link.is_none() {
                    self.link = Some(crate::link::LinkConfig::default());
                }
            }
            Some(false) => self.transports.retain(|t| *t != Transport::Link),
            None => {}
        }
        if let Some(v) = site.bool("frames.enabled") {
            self.frame_streams = v;
        }
        if let Some(v) = site.bool("regions.enabled") {
            self.regions = v;
        }
        if let Some(c) = self.codec.as_mut() {
            // (A receiver that takes compressed video only keeps saying so: SpeedHQ is
            // beyond it whatever the site prefers.)
            if let Some(u) = site
                .get("codec.use")
                .filter(|_| c.use_ != crate::codec::CodecUse::Only)
            {
                c.use_ = match u {
                    "never" => crate::codec::CodecUse::Never,
                    "prefer" => crate::codec::CodecUse::Prefer,
                    _ => crate::codec::CodecUse::Allow,
                };
            }
            if let Some(list) = site.list("codec.prefer") {
                c.prefer = list
                    .iter()
                    .filter_map(|n| crate::codec::Codec::from_name(n))
                    .collect();
            }
        }
        match site.get("sync.group") {
            Some("") => self.sync = None,
            // The program's other choices (delay, clock, a renderer's lead) stay: the site
            // names the group.
            Some(g) => match self.sync.as_mut() {
                Some(s) => s.group = g.chars().take(crate::sync::MAX_GROUP).collect(),
                None => {
                    self.sync = Some(crate::sync::SyncConfig::new(
                        g,
                        crate::sync::SyncDelay::Auto,
                    ))
                }
            },
            None => {}
        }
        if let (Some(s), Some(d)) = (self.sync.as_mut(), site.get("sync.delay")) {
            let parsed = match d.split_once(':') {
                None if d == "auto" => Some(crate::sync::SyncDelay::Auto),
                Some(("frames", n)) => n.parse().ok().map(crate::sync::SyncDelay::Frames),
                Some(("ms", n)) => n.parse().ok().map(crate::sync::SyncDelay::Millis),
                _ => None,
            };
            if let Some(p) = parsed {
                s.delay = p;
            }
        }
    }

    /// Defaults for receiving `source`: QUIC, full quality, reconnect on, planes only
    /// (no RGBA), a queue of 8 pictures (none older than 250 ms) and 500 ms of sound, no
    /// encryption.
    pub fn new(source: &str) -> Self {
        InputConfig {
            source: source.into(),
            receiver_name: "receiver".into(),
            transports: vec![Transport::Link, Transport::Quic],
            quic_port: 0,
            low_bandwidth: false,
            legacy: false,
            discovery_server: None,
            mdns_fallback: MdnsFallback::default(),
            interface: None,
            reconnect: true,
            rgba: None,
            color: ColorConfig::default(),
            queue: 8,
            queue_wait: Duration::from_millis(250),
            sound_queue: Duration::from_millis(500),
            keep_media: false,
            skip_late: true,
            picture_rate: None,
            parallel_decode: None,
            receive_video: true,
            machine: true,
            #[cfg(feature = "gpu")]
            gpu: None,
            audio_channels: None,
            kind: None,
            lossless_audio: true,
            secure: None,
            precise: false,
            precise_hdr: None,
            precise_only: false,
            coefficients: false,
            precise_coefficients: false,
            monitoring: true,
            local: false,
            max_picture: shq::Limits::INPUT,
            link: None,
            frame_streams: false,
            sync: None,
            max_size: None,
            picture_every: None,
            codec: None,
            regions: false,
            raw_fields: false,
            identify: false,
            accept_420: true,
            two_networks: true,
        }
    }
}
