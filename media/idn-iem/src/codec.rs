//! The flow's coding (spec/extensions/idn-iem.md §I.3): each channel its own Opus stream,
//! mono, 48 kHz, in frames of [`crate::FRAME_SAMPLES`] (5 ms), restricted low delay (the
//! CELT layer alone: 2.5 ms look-ahead), [`crate::BITRATE`] constrained VBR. A decoder takes
//! frames up to [`crate::MAX_FRAME_SAMPLES`]. The Opus itself is idn-voice-audio's (libopus
//! 1.6.1, pinned there: the coding is part of the wire format).

use idn_voice_audio::opus::{App, EncoderConfig};

/// How far decoded sound lies behind the sound that was coded, samples at 48 kHz: the
/// flow's coder's look-ahead ([`Encoder::look_ahead`]), which no packet says.
pub const LOOK_AHEAD: usize = 120;

/// Encodes one channel.
pub struct Encoder {
    enc: idn_voice_audio::Encoder,
    frame: usize,
}

impl Encoder {
    /// For frames of `frame` samples at 48 kHz (120, 240, 480 or 960) at `bitrate` bit/s.
    pub fn new(frame: usize, bitrate: u32) -> Result<Encoder, String> {
        let enc = idn_voice_audio::Encoder::new(EncoderConfig {
            stereo: false,
            rate: crate::RATE,
            app: App::LowDelay,
            bitrate,
            constrained_vbr: true,
            voice_signal: false,
            fec_loss_pct: 0,
            // Middle complexity: 24 channels within a fraction of a core.
            middle_complexity: true,
        })
        .map_err(|e| e.to_string())?;
        Ok(Encoder { enc, frame })
    }

    /// One frame (exactly the frame's samples, −1…+1) as an Opus packet.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<&[u8], String> {
        if pcm.len() != self.frame {
            return Err(format!(
                "a frame is {} samples, not {}",
                self.frame,
                pcm.len()
            ));
        }
        self.enc.encode(pcm).map_err(|e| e.to_string())
    }

    /// Its look-ahead, samples at 48 kHz (part of the flow's latency).
    pub fn look_ahead(&mut self) -> usize {
        self.enc.look_ahead()
    }
}

/// Decodes one channel, concealing lost frames.
pub struct Decoder {
    dec: idn_voice_audio::Decoder,
}

impl Decoder {
    pub fn new() -> Result<Decoder, String> {
        Ok(Decoder {
            dec: idn_voice_audio::Decoder::new(false).map_err(|e| e.to_string())?,
        })
    }

    /// A frame's samples at 48 kHz; `None` for a frame that was lost (`samples` long: the
    /// decoder conceals it from what came before).
    pub fn decode(&mut self, frame: Option<&[u8]>, samples: usize) -> Result<&[f32], String> {
        self.dec
            .decode(frame, false, samples)
            .map_err(|e| e.to_string())
    }

    /// [`decode`](Self::decode) on the audio thread: a frame it can't decode is `None`,
    /// no error text made there.
    pub(crate) fn decode_quiet(&mut self, frame: Option<&[u8]>, samples: usize) -> Option<&[f32]> {
        self.dec.decode_quiet(frame, false, samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME_SAMPLES;

    fn sine(f: f32, n: usize, start: usize) -> Vec<f32> {
        (start..start + n)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * f * i as f32 / 48_000.0).sin())
            .collect()
    }

    /// A 1 kHz tone through the coding comes back as the tone (after the codec's delay),
    /// within a small error; a lost frame is concealed (no silence, no error).
    #[test]
    fn opus_round_trip() {
        let mut enc = Encoder::new(FRAME_SAMPLES, crate::BITRATE).unwrap();
        let mut dec = Decoder::new().unwrap();
        let delay = enc.look_ahead();
        assert_eq!(delay, LOOK_AHEAD);
        let total = FRAME_SAMPLES * 200;
        let src = sine(1000.0, total, 0);
        let mut out = Vec::new();
        for (k, f) in src.chunks(FRAME_SAMPLES).enumerate() {
            let pkt = enc.encode(f).unwrap().to_vec();
            assert!(pkt.len() < 100, "{} bytes at 64 kbit/s, 5 ms", pkt.len());
            let lost = k == 150;
            let pcm = dec
                .decode((!lost).then_some(&pkt[..]), FRAME_SAMPLES)
                .unwrap();
            assert_eq!(pcm.len(), FRAME_SAMPLES);
            if lost {
                assert!(pcm.iter().any(|v| v.abs() > 0.01), "concealed, not silent");
            }
            out.extend_from_slice(pcm);
        }
        // Compared over a stretch well clear of the start and the lost frame.
        let (a, b) = (FRAME_SAMPLES * 20, FRAME_SAMPLES * 140);
        let mut err = 0.0f64;
        let mut sig = 0.0f64;
        for i in a..b {
            let d = f64::from(out[i] - src[i - delay]);
            err += d * d;
            sig += f64::from(src[i - delay]).powi(2);
        }
        let snr = 10.0 * (sig / err.max(1e-12)).log10();
        assert!(snr > 20.0, "SNR {snr:.1} dB");
        assert!(enc.encode(&[0.0; 10]).is_err());
    }
}
