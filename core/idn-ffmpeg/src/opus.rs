//! Opus (RFC 6716) for a site link that is tight (idn-node.md §N.14.2): stereo 48 kHz in 20 ms
//! packets, about 128 kbit/s instead of 2.3 Mbit/s of 24-bit samples. The same libopus as
//! IDN Voice and WHEP (idn-voice-audio's, bundled); a build without it (no `voice` or
//! `whep` feature) sends samples and says so in its hello.

use std::io;

/// Whether this build codes Opus (the link's hello says it).
pub(crate) const AVAILABLE: bool = cfg!(any(feature = "voice", feature = "whep"));

/// The link's Opus bit rate, kbit/s.
const LINK_KBPS: u32 = 128;
/// The link's packets, ms.
const LINK_FRAME_MS: u32 = 20;

/// Samples a channel in each of the link's packets.
pub(crate) const PACKET: i64 = 960;
/// The encoder's look-ahead (2.5 ms, its low-delay layer's): what is decoded from a packet
/// begins this many samples before what the packet was made of.
pub(crate) const LOOK_AHEAD: i64 = 120;

/// Opus for the link: stereo 48 kHz, 20 ms packets, 128 kbit/s.
pub(crate) struct OpusEncoder(
    #[cfg(any(feature = "voice", feature = "whep"))] idn_voice_audio::StreamEncoder,
);

impl OpusEncoder {
    pub(crate) fn open() -> io::Result<Self> {
        #[cfg(any(feature = "voice", feature = "whep"))]
        {
            idn_voice_audio::StreamEncoder::new(
                idn_voice_audio::EncoderConfig::feed(LINK_KBPS),
                LINK_FRAME_MS,
            )
            .map(OpusEncoder)
        }
        #[cfg(not(any(feature = "voice", feature = "whep")))]
        {
            let _ = (LINK_KBPS, LINK_FRAME_MS);
            Err(io::Error::other("this build has no Opus"))
        }
    }

    /// Stereo sound (`ch`: left, right at 48 kHz) in; whole packets out.
    pub(crate) fn push(&mut self, ch: &[Vec<f32>]) -> io::Result<Vec<Vec<u8>>> {
        #[cfg(any(feature = "voice", feature = "whep"))]
        {
            self.0.push(ch)
        }
        #[cfg(not(any(feature = "voice", feature = "whep")))]
        {
            let _ = ch;
            Err(io::Error::other("this build has no Opus"))
        }
    }
}

/// The link's Opus decoder.
pub(crate) struct OpusDecoder(
    #[cfg(any(feature = "voice", feature = "whep"))] idn_voice_audio::opus::Decoder,
);

/// A stereo decoder for the link's packets.
pub(crate) fn decoder() -> io::Result<OpusDecoder> {
    #[cfg(any(feature = "voice", feature = "whep"))]
    {
        idn_voice_audio::opus::Decoder::new(true).map(OpusDecoder)
    }
    #[cfg(not(any(feature = "voice", feature = "whep")))]
    {
        Err(io::Error::other("this build has no Opus"))
    }
}

impl OpusDecoder {
    /// One packet: `[left, right]` at 48 kHz.
    pub(crate) fn decode(&mut self, packet: &[u8]) -> io::Result<Vec<Vec<f32>>> {
        #[cfg(any(feature = "voice", feature = "whep"))]
        {
            let (mut l, mut r) = (Vec::new(), Vec::new());
            self.0
                .decode_stereo(Some(packet), false, 0, &mut l, &mut r)?;
            Ok(vec![l, r])
        }
        #[cfg(not(any(feature = "voice", feature = "whep")))]
        {
            let _ = packet;
            Err(io::Error::other("this build has no Opus"))
        }
    }
}

#[cfg(all(test, any(feature = "voice", feature = "whep")))]
mod tests {
    use super::*;

    /// A tone through the encoder and the decoder comes out about as loud, in 20 ms
    /// packets at about the link's rate.
    #[test]
    fn a_tone_crosses() {
        let mut enc = OpusEncoder::open().unwrap();
        let mut dec = decoder().unwrap();
        let tone: Vec<f32> = (0..48_000)
            .map(|i| 0.25 * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin())
            .collect();
        let packets = enc.push(&[tone.clone(), tone]).unwrap();
        assert!(packets.len() >= 48, "{} packets", packets.len());
        let bytes: usize = packets.iter().map(Vec::len).sum();
        let kbps = bytes as f64 * 8.0 / (packets.len() as f64 * 0.02) / 1000.0;
        assert!(kbps < LINK_KBPS as f64 * 1.2, "{kbps:.0} kbit/s");
        let mut peak = 0f32;
        for p in &packets[10..] {
            let ch = dec.decode(p).unwrap();
            assert_eq!(ch[0].len(), 960);
            peak = ch[0].iter().fold(peak, |m, s| m.max(s.abs()));
        }
        assert!(peak > 0.15 && peak < 0.35, "peak {peak}");
    }
}
