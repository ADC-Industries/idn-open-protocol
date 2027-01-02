//! Which destinations share an encode, and what the encodes running are.

use super::*;

/// What a destination asks of its encode.
#[derive(Debug, Clone, Copy)]
pub(super) struct Asked<'a> {
    pub(super) settings: &'a StreamSettings,
    /// It is a recording (else a stream).
    pub(super) file: bool,
    /// An encoder of its own.
    pub(super) own: bool,
    /// 8 bits (SDR) even for an HDR output: an H.264 stream over RTMP.
    pub(super) sdr_only: bool,
}

/// What of the output fed to a gateway decides whether two destinations' encodes differ.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fed {
    /// Its sound is known to come at 48 kHz: a stream's sound and a recording's are the same.
    pub(super) at_48k: bool,
    /// It is known to be SDR and of 8 bits: an encode for it is 8 bits whoever asks.
    pub(super) sdr: bool,
}

impl Group {
    /// Whether this encode serves a destination that asks for `a` too: everything that shows
    /// in its packets is as asked. (What only says how a file is written doesn't matter, nor
    /// to a stream how many sound tracks there are: it sends the first.)
    pub(super) fn serves(&self, a: &Asked, fed: Fed) -> bool {
        if self.own || a.own || self.stop.load(Ordering::Relaxed) {
            return false;
        }
        let same = self.settings.same_encode(a.settings)
            || (!a.file
                && self.settings.same_encode(&StreamSettings {
                    audio_tracks: self.settings.audio_tracks,
                    ..a.settings.clone()
                }));
        // Streams and recordings share one encode at 48 kHz; at another rate the streams'
        // sound is converted to 48 kHz and the recordings' isn't, so they don't (they were
        // once split always, two video encodes for one setting). (Apart too while the rate
        // isn't known.)
        let other_kind = if a.file { &self.streams } else { &self.files };
        same && (fed.sdr || self.sdr_only.load(Ordering::Relaxed) == a.sdr_only)
            && (fed.at_48k || !other_kind.load(Ordering::Relaxed))
    }

    /// A destination that asked for `a` was added. It starts on a keyframe, asked for at
    /// once (it waited for the encode's next one, up to the whole interval).
    pub(super) fn joined(&self, a: &Asked) {
        let kind = if a.file { &self.files } else { &self.streams };
        kind.store(true, Ordering::Relaxed);
        if a.sdr_only {
            self.sdr_only.store(true, Ordering::Relaxed);
        }
        self.keyframe.store(true, Ordering::Relaxed);
    }

    /// Its status; `None` when it feeds nothing (any more).
    pub(super) fn encode_status(&self) -> Option<EncodeStatus> {
        let destinations: Vec<u64> = self.dests.lock_ok().iter().map(|d| d.id).collect();
        if self.stop.load(Ordering::Relaxed) || destinations.is_empty() {
            return None;
        }
        Some(EncodeStatus {
            id: self.id,
            codec: self.settings.codec,
            size: self.settings.size,
            video_kbps: (self.bitrate.load(Ordering::Relaxed) / 1000) as u32,
            own: self.own,
            destinations,
        })
    }
}

/// One encode a gateway runs, and the destinations that share it ([`Gateway::encoders`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeStatus {
    /// Its number, unique in this program ([`DestinationStatus::encode`]).
    pub id: u64,
    /// The codec asked for.
    pub codec: Codec,
    /// The size it fits the picture into; `None`: the output's own.
    pub size: Option<(usize, usize)>,
    /// The video bit rate it encodes at now, kbit/s.
    pub video_kbps: u32,
    /// For its first destination alone ([`AddOptions::own_encoder`], an adaptive stream, a
    /// recording with [`StreamSettings::own_recording`]), and recordings of what that one is
    /// sent ([`Gateway::record`]).
    pub own: bool,
    /// The destinations it feeds, by id: more than one share it.
    pub destinations: Vec<u64>,
}

/// A number for a new encode.
pub(super) fn next_encode() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDR_48K: Fed = Fed {
        at_48k: true,
        sdr: true,
    };

    /// An encode of `settings` begun for a recording, or a stream (`sdr_only` as asked).
    fn encode(settings: &StreamSettings, file: bool, sdr_only: bool) -> Arc<Group> {
        let mut g = testing::group(Vec::new());
        let own = Arc::get_mut(&mut g).expect("nobody else has it");
        own.settings = settings.clone();
        own.own = false;
        own.streams = AtomicBool::new(!file);
        own.files = AtomicBool::new(file);
        own.sdr_only = AtomicBool::new(sdr_only);
        g
    }

    fn asked(settings: &StreamSettings, file: bool) -> Asked<'_> {
        Asked {
            settings,
            file,
            own: false,
            sdr_only: false,
        }
    }

    /// A recording shares the stream's encode when their settings match, and the other way
    /// round; every setting that shows in the packets keeps them apart.
    #[test]
    fn a_recording_shares_the_streams_encode() {
        let s = StreamSettings::default();
        let g = encode(&s, false, false);
        assert!(g.serves(&asked(&s, true), SDR_48K));
        assert!(encode(&s, true, false).serves(&asked(&s, false), SDR_48K));
        let others = [
            StreamSettings {
                codec: Codec::Hevc,
                ..s.clone()
            },
            StreamSettings {
                bits: Bits::Eight,
                ..s.clone()
            },
            StreamSettings {
                size: Some((1280, 720)),
                ..s.clone()
            },
            StreamSettings {
                video_mbps: 12.0,
                ..s.clone()
            },
            StreamSettings {
                audio_kbps: 256,
                ..s.clone()
            },
            StreamSettings {
                keyframe_interval: Duration::from_secs(1),
                ..s.clone()
            },
            StreamSettings {
                cut_stops: false,
                ..s.clone()
            },
            StreamSettings {
                audio_tracks: 2,
                ..s.clone()
            },
        ];
        for o in &others {
            assert!(!g.serves(&asked(o, true), SDR_48K), "{o:?}");
        }
        // One of its own is nobody else's.
        let own = Asked {
            own: true,
            ..asked(&s, true)
        };
        assert!(!g.serves(&own, SDR_48K));
        assert!(!testing::group(Vec::new()).serves(&asked(&s, true), SDR_48K));
    }

    /// A stream sends the first sound track of a recording that has more: one encode.
    #[test]
    fn a_stream_shares_a_recording_with_more_sound_tracks() {
        let one = StreamSettings::default();
        let four = StreamSettings {
            audio_tracks: 4,
            ..one.clone()
        };
        let g = encode(&four, true, false);
        assert!(g.serves(&asked(&one, false), SDR_48K));
        assert!(
            !g.serves(&asked(&one, true), SDR_48K),
            "a file has them all"
        );
    }

    /// Kept apart where the packets differ: at another sound rate than 48 kHz (or before it
    /// is known), and an RTMP H.264 stream of an output that is HDR (or may be).
    #[test]
    fn the_output_decides_whether_a_stream_and_a_recording_differ() {
        let s = StreamSettings::default();
        let g = encode(&s, false, true);
        let fed = |at_48k, sdr| Fed { at_48k, sdr };
        assert!(g.serves(&asked(&s, true), fed(true, true)));
        assert!(!g.serves(&asked(&s, true), fed(false, true)));
        assert!(!g.serves(&asked(&s, true), fed(true, false)));
        let rtmp = Asked {
            sdr_only: true,
            ..asked(&s, false)
        };
        assert!(g.serves(&rtmp, fed(false, false)), "two such streams");
    }

    /// One that joins starts on a keyframe asked for at once; it leaves without the others
    /// noticing, and the list says who shares.
    #[test]
    fn joining_asks_for_a_keyframe_and_leaving_for_nothing() {
        let s = StreamSettings::default();
        let gw = Gateway::new(Arc::new(Ffmpeg::probe()));
        let a = testing::recording("/nowhere/a.mp4".into(), &s);
        let b = testing::recording("/nowhere/b.mp4".into(), &s);
        let g = testing::group(vec![a.clone(), b.clone()]);
        gw.groups.lock_ok().push(g.clone());
        g.joined(&asked(&s, true));
        assert!(g.keyframe.swap(false, Ordering::Relaxed));
        let e = gw.encoders();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].destinations, [a.id, b.id]);
        assert!(gw.status().iter().all(|d| d.encode == e[0].id));
        gw.remove(b.id);
        assert!(!g.keyframe.load(Ordering::Relaxed));
        assert_eq!(gw.encoders()[0].destinations, [a.id]);
        gw.remove(a.id);
        assert!(gw.encoders().is_empty());
        a.set(State::Done);
        b.set(State::Done);
    }
}
