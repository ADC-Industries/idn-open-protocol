//! An output's sound: blocks sent as they come or at their time, coded or not, and how
//! much the receivers want.

use super::*;

/// How [`Output::send_audio`] sends a block. The default (everything `None`) is the usual
/// case: on the output's clock, stamped with the time of the call, float audio only.
///
/// ```
/// use idn_open_protocol::api::AudioOptions;
/// let opts = AudioOptions {
///     timecode: Some(0),
///     ..AudioOptions::default()
/// };
/// # let _ = opts;
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioOptions {
    /// The block's timecode, in 100 ns units. `None`: on the output's clock, which video
    /// timecodes use too (so recorders can line them up): continuing sample-accurately
    /// from the previous block while blocks arrive on time, and re-synchronised to the
    /// clock after a gap or drift of more than 50 ms.
    pub timecode: Option<i64>,
    /// The block's timestamp (100 ns since 1970, UTC: when its first sample was taken).
    /// Receivers playing live line audio up with video by it. `None`: the time of the
    /// call. Give it for sound that waited in a buffer.
    pub timestamp: Option<i64>,
    /// The same sound as AAC (a file's): IDN inputs that get compressed video from this
    /// output and decode AAC get the AAC frame as it is (§E.19.2); everyone else gets the
    /// block, which must be the same sound, decoded.
    pub coded: Option<crate::codec::CodedAudio>,
    /// The block was cut by the site clock: the sender's pacer follows site time
    /// ([`Source::Site`](crate::audio::pace::Source::Site), a network device's media
    /// clock). Its clock mark then says so (`paced="site"`, spec/extensions/idn-clock.md
    /// §C.3): a receiver paced by site time too then knows that the samples need no
    /// converting (§C.4). Only while the block's timestamp is site
    /// time (the mark is sent at all); `false`: the usual mark.
    pub paced_by_site: bool,
    /// The timestamps run on a clock of the source's own (a network stream's media clock
    /// that this machine doesn't follow), not on this machine's: the block goes out with no
    /// clock mark, also while the site clock is usable, and receivers play it by its
    /// arrivals. (Marked as site time, a stream 50 ppm off the site was moved away from its
    /// time by 3 ms a minute, and whoever played by it with it.)
    pub own_clock: bool,
    /// Where the block's first sample lies on the sample timeline, and what has been added
    /// to the sound since it was taken. Receivers that take it (`audio-account/1`) get it
    /// with the block ([`AudioIn::account`](crate::input::AudioIn::account)); for the others
    /// nothing changes. `None`: not said.
    pub account: Option<idn_sound::time::Account>,
}

/// The clock mark of a block sent with these options (idn-clock.md §C.3): none on a clock
/// of the source's own or without a usable site clock; paced by the site clock, said so.
pub(super) fn sound_mark(own_clock: bool, paced_by_site: bool) -> Option<String> {
    if own_clock {
        return None;
    }
    let tag = clock_tag()?;
    Some(if paced_by_site {
        crate::ext::with_paced(tag)
    } else {
        tag
    })
}

impl Output {
    /// Sends audio on its own, independently of video: in blocks of any length (up to a
    /// second), as an audio callback delivers them. Never blocks; goes out at once.
    /// `opts` gives the block's timecode, timestamp and AAC when they aren't the default
    /// ([`AudioOptions`]).
    ///
    /// The block is taken, not copied: its channels go on as they are to the threads
    /// sending to receivers, which may hold them after this returns. A sender that reuses
    /// its buffers moves a filled block in and fills new ones for the next.
    ///
    /// Errors: [`SendError::BadAudio`] for no channels, more than 256, channels of
    /// different lengths, an empty or over-long block, more than
    /// [`MAX_AUDIO_TOTAL`](crate::media::MAX_AUDIO_TOTAL) samples in all (channels ×
    /// samples), or a sample rate receivers don't play;
    /// [`SendError::Closed`] once the output is stopping.
    pub fn send_audio(&self, audio: AudioBlock, opts: AudioOptions) -> Result<(), SendError> {
        let AudioOptions {
            timecode,
            timestamp,
            coded,
            paced_by_site,
            own_clock,
            account,
        } = opts;
        if self.shared.stop.load(Ordering::Relaxed) {
            return Err(SendError::Closed);
        }
        check_audio(&audio)?;
        self.tell_node_channels(&audio);
        let n = audio.channels[0].len() as i64;
        let timecode = {
            let mut clock = self.shared.audio_timecode.lock_ok();
            let rate = audio.sample_rate;
            let next = clock.filter(|c| c.rate == rate).map(|c| c.next());
            let tc = timecode
                .unwrap_or_else(|| clock_tc(self.shared.clock.now(), next, 500_000, 500_000));
            // Continuing: count samples from the base, so block rounding never adds
            // up; otherwise this block is the new base.
            *clock = Some(match *clock {
                Some(c) if next == Some(tc) => AudioClock {
                    samples: c.samples + n as u64,
                    ..c
                },
                _ => AudioClock {
                    base: tc,
                    samples: n as u64,
                    rate,
                },
            });
            tc
        };
        static AUDIO_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let m = MediaFrame {
            fourcc: Fourcc::Shq2,
            frame_rate: self.shared.format.lock_ok().frame_rate,
            audio: audio.channels,
            sample_rate: audio.sample_rate,
            timecode,
            timestamp: timestamp.unwrap_or_else(now_100ns),
            // A shared clock: receivers on the same grandmaster may play by time (§C.4);
            // paced by it, said so (§C.3).
            metadata: sound_mark(own_clock, paced_by_site),
            account,
            // Ids of their own (the top two bits set), for the AAC that may go with it.
            content_id: coded
                .is_some()
                .then(|| (3 << 62) | AUDIO_IDS.fetch_add(1, Ordering::Relaxed)),
            ..Default::default()
        };
        match coded {
            Some(c) => self.sender.send_coded_audio(m, c),
            None => self.sender.send(m),
        }
        Ok(())
    }

    /// Says where this output's sound comes from (idn-routing.md §A.16): a sound card's
    /// inputs, a network device's channels, a desk's buses. Shown with the transmitter in
    /// the Site Manager's matrix; sent again (and kept for a reconnect) when it changes.
    /// Nothing happens without the machine's Node.
    pub fn set_audio_origin(&self, origin: &crate::node::routing::AudioOrigin) {
        if let Some(r) = &self.identity().node {
            let a = origin.attrs();
            let attrs: Vec<(&str, &str)> = a.iter().map(|(k, v)| (*k, v.as_str())).collect();
            r.update(&attrs);
        }
    }

    /// Its sound channels renamed ([`OutputConfig::audio_labels`]), the output and its
    /// receivers as they are: the Site Manager's matrix shows the new names. Nothing
    /// happens without the machine's Node.
    pub fn set_audio_labels(&self, labels: Vec<String>) {
        let attr = crate::node::routing::labels_attr(&labels);
        *self.audio_labels.lock_ok() = labels;
        // (Not listed yet: told with its channels, `tell_node_channels`.)
        if let Some(r) = &self.identity().node
            && self.node_channels.load(Ordering::Relaxed) != 0
        {
            r.update(&[("labels", attr.as_str())]);
        }
    }

    /// The Node lists this output as a transmitter once its channel count is known, and
    /// again when it changes (idn-routing.md §A.3).
    pub(super) fn tell_node_channels(&self, a: &AudioBlock) {
        let ch = a.channels.len() as u32;
        if let Some(r) = &self.identity().node
            && self.node_channels.swap(ch, Ordering::Relaxed) != ch
        {
            let channels = ch.to_string();
            let labels = crate::node::routing::labels_attr(&self.audio_labels.lock_ok());
            let mut attrs = vec![("audio_channels", channels.as_str())];
            if !labels.is_empty() {
                attrs.push(("labels", labels.as_str()));
            }
            r.update(&attrs);
        }
        // The matrix's meters, while one watches (node/meters.rs).
        if let Some(m) = &self.identity().meter
            && crate::node::meters::on()
        {
            m.add(&a.channels);
        }
    }

    /// Whether anything wants this output's pictures with their samples in this memory:
    /// a receiver over the network or reading this machine's shared memory other than
    /// on the GPU, multicast, a tap that wants pictures now. While nothing does, a
    /// picture composed on the GPU can be sent with
    /// [`send_planes_gpu_sizes`](Output::send_planes_gpu_sizes), never read back.
    pub fn samples_wanted(&self) -> bool {
        self.sender.samples_wanted()
    }

    /// As [`samples_wanted`](Output::samples_wanted), not counting receivers on this
    /// machine taking pictures through its shared memory (§E.26). While this is false and
    /// `samples_wanted` true, only they want the samples: a picture read back from the GPU
    /// can be written straight into the shared memory with
    /// [`send_planes_filled`](Output::send_planes_filled), never copied into this
    /// process's memory first.
    pub fn samples_wanted_off_ring(&self) -> bool {
        self.sender.samples_wanted_off_ring()
    }
}
