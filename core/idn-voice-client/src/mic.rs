//! The microphone's side: PCM from the app in pieces of any length, cut into frames of the
//! talk's length (its channel's `frame_ms`, else the site's, taken at each talk's start;
//! the server's `talking` may change it) and coded; nothing
//! kept while not talking. A rate Opus codes ([`crate::MIC_RATES`]) is coded as it comes;
//! any other (a 44.1 kHz phone) is converted to 48 kHz first.

use idn_voice_audio::timed::mic::ToRate;
use idn_voice_audio::{Encoder, EncoderConfig};
use std::io;

pub(crate) struct Mic {
    enc: Option<Encoder>,
    /// A rate Opus doesn't code: the rate and its converter to 48 kHz.
    conv: Option<(u32, ToRate)>,
    /// Samples at the encoder's rate not yet a whole frame.
    buf: Vec<f32>,
    /// `Config::fec_loss_pct`.
    fec_loss: u8,
    /// The frame's length, ms (10 or 20).
    frame_ms: u32,
}

impl Mic {
    pub fn new(fec_loss: u8) -> Mic {
        Mic {
            enc: None,
            conv: None,
            buf: Vec::new(),
            fec_loss,
            frame_ms: 20,
        }
    }

    /// The frame length from now on (a talk's start): 10 or 20 ms. What is held of a
    /// frame of the old length goes.
    pub fn set_frame_ms(&mut self, ms: u32) {
        let ms = if ms == 10 { 10 } else { 20 };
        if ms != self.frame_ms {
            self.frame_ms = ms;
            self.buf.clear();
        }
    }

    /// Takes `pcm` at `rate` (any, above 0); each whole frame's packet to `send`.
    pub fn push(&mut self, pcm: &[f32], rate: u32, mut send: impl FnMut(&[u8])) -> io::Result<()> {
        if rate == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a microphone at 0 Hz",
            ));
        }
        let native = crate::MIC_RATES.contains(&rate);
        let coded = if native { rate } else { crate::SPEAKER_RATE };
        if self.enc.as_ref().is_none_or(|e| e.rate() != coded) {
            self.enc = Some(Encoder::new(EncoderConfig::handset(coded, self.fec_loss))?);
            self.buf.clear();
        }
        if native {
            self.conv = None;
            self.buf.extend_from_slice(pcm);
        } else {
            if self.conv.as_ref().is_none_or(|(r, _)| *r != rate) {
                let conv = ToRate::new(rate, crate::SPEAKER_RATE).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("a microphone at {rate} Hz can't be converted"),
                    )
                })?;
                self.conv = Some((rate, conv));
            }
            if let Some((_, c)) = self.conv.as_mut() {
                c.process(pcm, &mut self.buf);
            }
        }
        let Some(enc) = self.enc.as_mut() else {
            return Ok(());
        };
        let frame = enc.frame(self.frame_ms);
        let mut at = 0;
        let mut r = Ok(());
        while self.buf.len() - at >= frame {
            // A frame that fails to code is skipped, not tried again with the next push
            // (which would send the frames before it twice).
            match enc.encode(&self.buf[at..at + frame]) {
                Ok(p) => send(p),
                Err(e) => r = Err(e),
            }
            at += frame;
        }
        self.buf.drain(..at);
        r
    }

    /// The talk ends: what is left of a frame, padded with silence, to `send` (the last
    /// syllable isn't cut).
    pub fn finish(&mut self, mut send: impl FnMut(&[u8])) {
        if let Some(enc) = self.enc.as_mut()
            && !self.buf.is_empty()
        {
            self.buf.resize(enc.frame(self.frame_ms), 0.0);
            if let Ok(p) = enc.encode(&self.buf) {
                send(p);
            }
        }
        self.clear();
    }

    /// Not talking: anything held is dropped (a converter's history with it).
    pub fn clear(&mut self) {
        self.buf.clear();
        self.conv = None;
    }
}

/// i16 samples as −1…+1.
pub(crate) fn to_f32(pcm: &[i16], out: &mut [f32]) {
    for (o, &s) in out.iter_mut().zip(pcm) {
        *o = f32::from(s) / 32_768.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_of_any_length_make_whole_20_ms_frames() {
        let mut m = Mic::new(10);
        let mut packets = 0;
        // 7 ms pieces at 48 kHz: 336 samples; 30 of them are 210 ms, 10 frames and a bit.
        for _ in 0..30 {
            m.push(&[0.1; 336], 48_000, |_| packets += 1).unwrap();
        }
        assert_eq!(packets, 10);
        m.finish(|_| packets += 1);
        assert_eq!(packets, 11);
        m.finish(|_| packets += 1);
        assert_eq!(packets, 11, "nothing left");
        // A new rate: frames of its own length (16 kHz: 320 samples).
        m.push(&[0.1; 640], 16_000, |_| packets += 1).unwrap();
        assert_eq!(packets, 13);
        // 44.1 kHz: converted to 48 kHz, a second in 0.1 s pieces is 50 frames, less the
        // converter's delay.
        m.clear();
        let mut at44 = 0;
        for _ in 0..10 {
            m.push(&[0.1; 4_410], 44_100, |p| {
                assert_eq!(idn_voice_audio::packet_samples(p), Some(960));
                at44 += 1;
            })
            .unwrap();
        }
        assert!((49..=50).contains(&at44), "{at44} frames");
        // No microphone's rate, and one too far off to be converted: refused, not played wrong.
        assert!(m.push(&[0.0; 10], 0, |_| {}).is_err());
        assert!(m.push(&[0.0; 10], 100, |_| {}).is_err());
        let mut f = [9.0; 3];
        to_f32(&[i16::MIN, 0, 16_384], &mut f);
        assert_eq!(f, [-1.0, 0.0, 0.5]);
    }

    #[test]
    fn a_low_latency_site_s_frames_are_10_ms() {
        let mut m = Mic::new(10);
        m.set_frame_ms(10);
        let mut sizes = Vec::new();
        // 210 ms at 48 kHz: 21 frames of 480 samples.
        for _ in 0..30 {
            m.push(&[0.1; 336], 48_000, |p| {
                sizes.push(idn_voice_audio::packet_samples(p))
            })
            .unwrap();
        }
        assert_eq!(sizes.len(), 21);
        assert!(sizes.iter().all(|s| *s == Some(480)), "{sizes:?}");
        // Back to 20 ms for the next talk.
        m.clear();
        m.set_frame_ms(20);
        let mut n = 0;
        m.push(&[0.1; 960], 48_000, |_| n += 1).unwrap();
        assert_eq!(n, 1);
    }
}
