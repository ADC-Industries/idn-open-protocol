//! An IDN source's sound made ready for phones and browsers, one way for every program
//! that does it (an IEM channel's feed for IDN Voice, `voice_feed`; listening on phones
//! and browser viewing, WHEP): the input's float sound, or its AAC decoded (an NDI|HX
//! source's), from a chosen channel on (`SOURCE|ch=N`), made stereo at 48 kHz (a sinc
//! filter kept across blocks, §N.40) and coded once as Opus (idn-voice-audio's encoder: its
//! packet length may change between packets without a new stream).
//!
//! [`To48k`] is the 48 kHz step alone, any channel count, for the gateways' streams too.

use idn_open_protocol::audio::resample::{Rate, simple};

/// A source and the first of the two channels taken from it (0-based): `SOURCE|ch=N` (N
/// from 1) takes channels N and N+1 (a desk's matrix or aux pair), `SOURCE` alone the
/// first two.
#[cfg(any(feature = "whep", feature = "voice"))]
pub(crate) fn source_and_channel(s: &str) -> (&str, usize) {
    match s.rsplit_once("|ch=") {
        Some((src, n)) => match n.trim().parse::<usize>() {
            Ok(n) if n >= 1 => (src.trim(), n - 1),
            _ => (s, 0),
        },
        None => (s, 0),
    }
}

/// Sound as two channels: a mono one on both sides, the first two of more; none for none.
#[cfg(any(feature = "whep", feature = "voice"))]
pub(crate) fn stereo<C: AsRef<[f32]>>(ch: &[C]) -> Vec<Vec<f32>> {
    match ch {
        [] => Vec::new(),
        [m] => vec![m.as_ref().to_vec(), m.as_ref().to_vec()],
        [l, r, ..] => vec![l.as_ref().to_vec(), r.as_ref().to_vec()],
    }
}

/// Sound at another rate to 48 kHz (Opus's rate, and every stream's, §N.40), through a
/// sinc filter kept across blocks; any channel count. Sound at 48 kHz, or a block with an
/// empty channel, passes as it is (the filter let go); should the filter not open, a
/// nearest-sample conversion of each block alone stands in.
#[derive(Default)]
pub(crate) struct To48k {
    /// The rate and channel count it was made for.
    conv: Option<(u32, usize, Rate)>,
}

impl To48k {
    /// `ch` at `rate` as 48 kHz, and where the block out starts against the block in, 100
    /// ns: before the input's end by what the filter holds and its delay (0 when nothing
    /// was converted).
    pub(crate) fn convert<C: AsRef<[f32]>>(&mut self, ch: &[C], rate: u32) -> (Vec<Vec<f32>>, i64) {
        if rate == 48_000 || rate == 0 || ch.is_empty() || ch.iter().any(|c| c.as_ref().is_empty())
        {
            self.conv = None;
            return (ch.iter().map(|c| c.as_ref().to_vec()).collect(), 0);
        }
        let n = ch.len();
        if self
            .conv
            .as_ref()
            .is_none_or(|(r, c, _)| *r != rate || *c != n)
        {
            self.conv = Rate::new(rate, 48_000, n, 480, 0.0)
                .ok()
                .map(|c| (rate, n, c));
        }
        let Some((_, _, c)) = self.conv.as_mut() else {
            return (
                ch.iter()
                    .map(|c| simple(c.as_ref(), rate, 48_000))
                    .collect(),
                0,
            );
        };
        let len = ch[0].as_ref().len() as i64;
        c.push(ch);
        let mut out = vec![Vec::new(); n];
        let _ = c.pull(|o, k| {
            for (d, s) in out.iter_mut().zip(o) {
                d.extend_from_slice(&s[..k]);
            }
        });
        let k = out.first().map_or(0, Vec::len) as i64;
        let r_in = i64::from(rate);
        let shift = (len - c.pending() as i64) * 10_000_000 / r_in
            - (c.output_delay() as i64 + k) * 10_000_000 / 48_000;
        (out, shift)
    }

    /// `ch` at `rate` as stereo at 48 kHz.
    #[cfg(any(feature = "whep", feature = "voice"))]
    pub(crate) fn stereo<C: AsRef<[f32]>>(&mut self, ch: &[C], rate: u32) -> Vec<Vec<f32>> {
        let two = stereo(ch);
        // At 48 kHz (the usual case) the two channels as they are: not copied again.
        if rate == 48_000 || rate == 0 || two.is_empty() || two.iter().any(|c| c.is_empty()) {
            self.conv = None;
            return two;
        }
        self.convert(&two, rate).0
    }

    /// The filter let go (the sound starts again: what it held must not come out ahead).
    pub(crate) fn reset(&mut self) {
        self.conv = None;
    }
}

#[cfg(any(feature = "whep", feature = "voice"))]
pub(crate) use feed::OpusFeed;

#[cfg(any(feature = "whep", feature = "voice"))]
mod feed {
    use super::To48k;
    use crate::failures::FailureRun;
    use crate::ffi::AudioDec;
    use ffmpeg_sys_next as ff;
    use idn_open_protocol::input::InputEvent;
    use idn_open_protocol::log::log;
    use idn_voice_audio::{EncoderConfig, StreamEncoder};
    use std::io;

    /// One source's sound to Opus: see the module.
    pub(crate) struct OpusFeed {
        /// For log lines.
        name: String,
        /// The first channel taken (0-based).
        first: usize,
        to48: To48k,
        /// The open AAC decoder and its AudioSpecificConfig.
        aac: Option<(Vec<u8>, AudioDec)>,
        failures: FailureRun,
        enc: Option<StreamEncoder>,
        kbps: u32,
        frame_ms: u32,
    }

    impl OpusFeed {
        /// For `name` (in log lines), from channel `first` on, at `kbps` kbit/s in packets
        /// of `frame_ms` (10 or 20).
        pub(crate) fn new(name: &str, first: usize, kbps: u32, frame_ms: u32) -> OpusFeed {
            OpusFeed {
                name: name.to_owned(),
                first,
                to48: To48k::default(),
                aac: None,
                failures: FailureRun::default(),
                enc: None,
                kbps,
                frame_ms,
            }
        }

        /// Packets of `frame_ms` (10 or 20) from the next one, in the same stream.
        pub(crate) fn set_frame_ms(&mut self, frame_ms: u32) {
            self.frame_ms = frame_ms;
            if let Some(e) = self.enc.as_mut()
                && e.frame_ms() != frame_ms
            {
                e.set_frame_ms(frame_ms);
            }
        }

        /// The packets' length, ms.
        pub(crate) fn frame_ms(&self) -> u32 {
            self.enc.as_ref().map_or(self.frame_ms, |e| e.frame_ms())
        }

        /// The stereo 48 kHz sound `ev` carries from the chosen channel on: its float
        /// sound, or its AAC decoded; nothing for anything else. An AAC packet that
        /// doesn't decode is dropped and the decoder opened again for the next (the feed
        /// goes on for its listeners); failing on and on is an error.
        pub(crate) fn sound(&mut self, ev: &InputEvent) -> io::Result<Vec<Vec<f32>>> {
            match ev {
                InputEvent::Audio(a) => {
                    // The sender sent only the channels asked for (`first` and the next):
                    // they start the block; else the block is all of the source's.
                    let from = if a.source_channels().is_some() {
                        0
                    } else {
                        self.first
                    };
                    let ch = a.channels.get(from..).unwrap_or_default();
                    Ok(self.to48.stereo(ch, a.header.sample_rate))
                }
                InputEvent::CompressedAudio(c) => {
                    if self.aac.as_ref().is_none_or(|a| a.0 != c.config) {
                        match AudioDec::open(ff::AVCodecID::AV_CODEC_ID_AAC, &c.config) {
                            Ok(d) => self.aac = Some((c.config.clone(), d)),
                            Err(e) => {
                                if self.failures.failed(&e)? {
                                    log(&format!("{}: opening the AAC decoder: {e}", self.name));
                                }
                                return Ok(Vec::new());
                            }
                        }
                    }
                    let Some((_, dec)) = self.aac.as_mut() else {
                        return Ok(Vec::new());
                    };
                    let decoded = match dec.decode(&c.data) {
                        Ok(ch) => {
                            self.failures.ok();
                            ch
                        }
                        Err(e) => {
                            if self.failures.failed(&e)? {
                                log(&format!("{}: AAC decode: {e}", self.name));
                            }
                            self.aac = None;
                            return Ok(Vec::new());
                        }
                    };
                    let ch = decoded.get(self.first..).unwrap_or_default();
                    Ok(self.to48.stereo(ch, c.header.sample_rate))
                }
                _ => Ok(Vec::new()),
            }
        }

        /// Stereo 48 kHz sound in (from [`OpusFeed::sound`]); Opus packets out, one per
        /// frame. The encoder opens with the first sound.
        pub(crate) fn encode(&mut self, ch: &[Vec<f32>]) -> io::Result<Vec<Vec<u8>>> {
            if ch.is_empty() {
                return Ok(Vec::new());
            }
            let enc = match self.enc.as_mut() {
                Some(e) => e,
                None => self.enc.insert(StreamEncoder::new(
                    EncoderConfig::feed(self.kbps),
                    self.frame_ms,
                )?),
            };
            enc.push(ch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "whep", feature = "voice"))]
    #[test]
    fn a_source_names_its_channel() {
        assert_eq!(source_and_channel("HOST (Desk)"), ("HOST (Desk)", 0));
        assert_eq!(source_and_channel("HOST (Desk)|ch=3"), ("HOST (Desk)", 2));
        assert_eq!(
            source_and_channel("HOST (Desk)|ch=0"),
            ("HOST (Desk)|ch=0", 0)
        );
        assert_eq!(
            source_and_channel("HOST (Desk)|ch=x"),
            ("HOST (Desk)|ch=x", 0)
        );
    }

    /// 44.1 kHz to 48 kHz: about as many samples as the time, every channel kept; 48 kHz
    /// and empty blocks pass as they are.
    #[test]
    fn sound_is_made_48_khz() {
        let mut t = To48k::default();
        let mut n = 0;
        for _ in 0..100 {
            let (out, _) = t.convert(&[vec![0.1; 441], vec![0.2; 441], vec![0.3; 441]], 44_100);
            assert_eq!(out.len(), 3);
            n += out[0].len();
        }
        assert!((n as i64 - 48_000).abs() < 1_000, "{n}");
        assert_eq!(t.convert(&[vec![0.5; 480]], 48_000).0, [vec![0.5; 480]]);
        assert_eq!(t.convert(&[vec![], vec![]], 44_100).0.len(), 2);
    }

    #[cfg(any(feature = "whep", feature = "voice"))]
    #[test]
    fn sound_is_made_stereo() {
        assert_eq!(stereo(&[vec![1.0]]), [vec![1.0], vec![1.0]]);
        assert_eq!(
            stereo(&[vec![1.0], vec![2.0], vec![3.0]]),
            [vec![1.0], vec![2.0]]
        );
        assert!(stereo::<Vec<f32>>(&[]).is_empty());
    }
}
