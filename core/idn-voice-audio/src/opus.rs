//! Opus (RFC 6716) through libopus itself, as each user configures it: a handset's voice
//! (mono, 24 kbit/s, in-band FEC: [`EncoderConfig::handset`]), a Voice feed's sound
//! (stereo, low delay, constrained VBR: [`EncoderConfig::feed`]), the desk's IEM flow (its
//! own settings, in idn-iem). A decoder takes packets of any length (each by its own
//! duration, [`packet_samples`](crate::ogg::packet_samples)), conceals a lost frame and
//! rebuilds one from the next packet's FEC.

use crate::ogg::MAX_PACKET_SAMPLES;
use opusic_c::{Application, Bitrate, Channels, InbandFec, SampleRate, Signal};
use std::io;

/// A handset's voice bitrate, bit/s (§V.8).
pub const HANDSET_BITRATE: u32 = 24_000;
/// The rates the encoder takes as they are, Hz (any other is converted to 48 kHz first,
/// by whoever feeds it).
pub const ENCODER_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];
/// The room for one coded packet, bytes (a 20 ms frame is at most 1275, RFC 6716 §3.2.1).
const PACKET_ROOM: usize = 4_000;

fn bad(what: &str, e: opusic_c::ErrorCode) -> io::Error {
    io::Error::other(format!("opus {what}: {e:?}"))
}

/// What the encoder is tuned for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    /// Speech (SILK and hybrid as it sees fit).
    Voip,
    /// The CELT layer alone: 2.5 ms look-ahead.
    LowDelay,
    /// Music and anything else heard closely (libopus's general audio): the best sound
    /// for its bits, with a longer look-ahead (6.5 ms), for sound coded ahead of time.
    Audio,
}

/// An encoder's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Two channels (interleaved in), else one.
    pub stereo: bool,
    /// The samples' rate, Hz: one of [`ENCODER_RATES`].
    pub rate: u32,
    pub app: App,
    /// Bit/s.
    pub bitrate: u32,
    /// Constrained VBR: near the rate asked (plain VBR ran a third over it), so a crowd of
    /// listeners fits the Wi-Fi it was planned for.
    pub constrained_vbr: bool,
    /// Tell the encoder it codes speech.
    pub voice_signal: bool,
    /// The loss its in-band FEC plans for, % (0: no FEC). Opus codes FEC only from about
    /// 10 %.
    pub fec_loss_pct: u8,
    /// Middle complexity (5): a phone's small core, or many channels within a fraction of
    /// one. Else libopus's own (the highest).
    pub middle_complexity: bool,
}

impl EncoderConfig {
    /// A handset's microphone at `rate` (§V.8): mono speech at [`HANDSET_BITRATE`] with
    /// in-band FEC planned for `fec_loss_pct` (over TCP and QUIC only the server's drops for
    /// a slow listener lose a frame), middle complexity (voice at 24 kbit/s gains little
    /// above it).
    pub fn handset(rate: u32, fec_loss_pct: u8) -> EncoderConfig {
        EncoderConfig {
            stereo: false,
            rate,
            app: App::Voip,
            bitrate: HANDSET_BITRATE,
            constrained_vbr: false,
            voice_signal: true,
            fec_loss_pct,
            middle_complexity: true,
        }
    }

    /// A Voice feed's sound (an IEM channel, a talk source, §V.9): stereo at 48 kHz, low
    /// delay, constrained VBR at `kbps` kbit/s (16 to 256).
    pub fn feed(kbps: u32) -> EncoderConfig {
        EncoderConfig {
            stereo: true,
            rate: 48_000,
            app: App::LowDelay,
            bitrate: kbps.clamp(16, 256) * 1000,
            constrained_vbr: true,
            voice_signal: false,
            fec_loss_pct: 0,
            middle_complexity: false,
        }
    }
}

impl EncoderConfig {
    /// A recording's sound coded ahead of time to be heard closely (a media library's
    /// recording played in a browser): 48 kHz, general audio, plain VBR at `kbps` kbit/s
    /// for the stream (6 to 510), libopus's highest complexity.
    pub fn music(stereo: bool, kbps: u32) -> EncoderConfig {
        EncoderConfig {
            stereo,
            rate: 48_000,
            app: App::Audio,
            bitrate: kbps.clamp(6, 510) * 1000,
            constrained_vbr: false,
            voice_signal: false,
            fec_loss_pct: 0,
            middle_complexity: false,
        }
    }
}

/// Encodes one stream, one frame at a time.
pub struct Encoder {
    enc: opusic_c::Encoder,
    cfg: EncoderConfig,
    out: Vec<u8>,
}

impl Encoder {
    pub fn new(cfg: EncoderConfig) -> io::Result<Encoder> {
        let sr = match cfg.rate {
            8_000 => SampleRate::Hz8000,
            12_000 => SampleRate::Hz12000,
            16_000 => SampleRate::Hz16000,
            24_000 => SampleRate::Hz24000,
            48_000 => SampleRate::Hz48000,
            r => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Opus codes 8000, 12000, 16000, 24000 or 48000 Hz, not {r}"),
                ));
            }
        };
        let ch = if cfg.stereo {
            Channels::Stereo
        } else {
            Channels::Mono
        };
        let app = match cfg.app {
            App::Voip => Application::Voip,
            App::LowDelay => Application::LowDelay,
            App::Audio => Application::Audio,
        };
        let mut enc = opusic_c::Encoder::new(ch, sr, app).map_err(|e| bad("encoder", e))?;
        let set = |r: Result<(), opusic_c::ErrorCode>| r.map_err(|e| bad("setting", e));
        set(enc.set_bitrate(Bitrate::Value(cfg.bitrate)))?;
        if cfg.constrained_vbr {
            set(enc.set_vbr(true))?;
            set(enc.set_vbr_constraint(true))?;
        }
        if cfg.voice_signal {
            set(enc.set_signal(Signal::Voice))?;
        }
        if cfg.fec_loss_pct > 0 {
            set(enc.set_inband_fec(InbandFec::Mode1))?;
            set(enc.set_packet_loss(cfg.fec_loss_pct))?;
        }
        if cfg.middle_complexity {
            set(enc.set_complexity(5))?;
        }
        Ok(Encoder {
            enc,
            cfg,
            out: vec![0; PACKET_ROOM],
        })
    }

    pub fn rate(&self) -> u32 {
        self.cfg.rate
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
    }

    /// Samples a channel in one frame of `ms` at its rate.
    pub fn frame(&self, ms: u32) -> usize {
        (self.cfg.rate * ms / 1000) as usize
    }

    /// One frame (−1…+1, interleaved when stereo; 2.5, 5, 10 or 20 ms at its rate) as an
    /// Opus packet.
    pub fn encode(&mut self, pcm: &[f32]) -> io::Result<&[u8]> {
        let n = self
            .enc
            .encode_float_to_slice(pcm, &mut self.out)
            .map_err(|e| bad("encode", e))?;
        Ok(&self.out[..n])
    }

    /// Its look-ahead, samples at 48 kHz (part of a flow's latency).
    pub fn look_ahead(&mut self) -> usize {
        self.enc.get_look_ahead().map_or(120, |v| v as usize)
    }
}

/// An encoder fed planar samples in pieces of any length, coding a packet per whole
/// frame. Its packet length (10 or 20 ms) may change between packets
/// ([`StreamEncoder::set_frame_ms`]) without starting a new stream, so the listeners'
/// decoders run on with no gap.
pub struct StreamEncoder {
    enc: Encoder,
    /// Samples a channel per packet.
    samples: usize,
    /// Interleaved samples not yet coded.
    fifo: Vec<f32>,
}

impl StreamEncoder {
    /// Packets of `frame_ms` (10 or 20; anything else is 20).
    pub fn new(cfg: EncoderConfig, frame_ms: u32) -> io::Result<StreamEncoder> {
        let mut e = StreamEncoder {
            enc: Encoder::new(cfg)?,
            samples: 0,
            fifo: Vec::new(),
        };
        e.set_frame_ms(frame_ms);
        Ok(e)
    }

    /// The packets' length, ms (10 or 20).
    pub fn frame_ms(&self) -> u32 {
        (self.samples * 1000 / self.enc.rate() as usize) as u32
    }

    /// Packets of `frame_ms` (10 or 20; anything else is 20) from the next one: the same
    /// stream goes on (what waits is coded in the new length).
    pub fn set_frame_ms(&mut self, frame_ms: u32) {
        self.samples = self.enc.frame(if frame_ms == 10 { 10 } else { 20 });
    }

    /// Planar samples in (two channels for a stereo encoder, one for mono; more are
    /// ignored, fewer give nothing); Opus packets out (one per frame).
    pub fn push(&mut self, ch: &[Vec<f32>]) -> io::Result<Vec<Vec<u8>>> {
        let width = if self.enc.cfg.stereo { 2 } else { 1 };
        match ch {
            [l, r, ..] if width == 2 => {
                for (a, b) in l.iter().zip(r) {
                    self.fifo.push(*a);
                    self.fifo.push(*b);
                }
            }
            [m, ..] if width == 1 => self.fifo.extend_from_slice(m),
            _ => return Ok(Vec::new()),
        }
        let mut out = Vec::new();
        let n = self.samples * width;
        while self.fifo.len() >= n {
            let p = self.enc.encode(&self.fifo[..n])?;
            if !p.is_empty() {
                out.push(p.to_vec());
            }
            self.fifo.drain(..n);
        }
        Ok(out)
    }
}

/// Decodes one stream at 48 kHz.
pub struct Decoder {
    dec: opusic_c::Decoder,
    stereo: bool,
    /// Interleaved: a packet's longest.
    pcm: Vec<f32>,
}

impl Decoder {
    /// For a stereo stream (`stereo`), else mono. (A stereo decoder takes a mono stream
    /// too: the same on both sides.)
    pub fn new(stereo: bool) -> io::Result<Decoder> {
        let ch = if stereo {
            Channels::Stereo
        } else {
            Channels::Mono
        };
        Ok(Decoder {
            dec: opusic_c::Decoder::new(ch, SampleRate::Hz48000).map_err(|e| bad("decoder", e))?,
            stereo,
            pcm: vec![0.0; MAX_PACKET_SAMPLES * if stereo { 2 } else { 1 }],
        })
    }

    pub fn stereo(&self) -> bool {
        self.stereo
    }

    /// One frame, interleaved when stereo: `packet` decoded (as long as it is); with
    /// `fec`, the frame before `packet` rebuilt from its FEC (`samples` a channel;
    /// concealed where the packet has none); without a packet, `samples` concealed from
    /// what came before (2.5 ms steps).
    pub fn decode(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
    ) -> io::Result<&[f32]> {
        self.decode_coded(packet, fec, samples)
            .map_err(|e| bad("decode", e))
    }

    /// [`decode`](Self::decode) for an audio thread: a packet it can't decode is `None`,
    /// no error made (its text was allocated there).
    pub fn decode_quiet(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
    ) -> Option<&[f32]> {
        self.decode_coded(packet, fec, samples).ok()
    }

    /// [`decode`](Self::decode), its error Opus's own code (nothing allocated).
    fn decode_coded(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
    ) -> Result<&[f32], opusic_c::ErrorCode> {
        let ch = if self.stereo { 2 } else { 1 };
        let room = match packet {
            // FEC and concealment give exactly the frame asked for.
            Some(_) if !fec => self.pcm.len(),
            _ => (samples * ch).min(self.pcm.len()),
        };
        let n =
            self.dec
                .decode_float_to_slice(packet.unwrap_or(&[]), &mut self.pcm[..room], fec)?;
        Ok(&self.pcm[..(n * ch).min(room)])
    }

    /// A frame of `out.len()` mono samples (a stereo stream mixed down), as [`decode`]
    /// says (`out` as long as the packet, [`packet_samples`](crate::ogg::packet_samples);
    /// for FEC or concealment as long as the frame lost). Whatever the packet held beyond `out` is dropped, and
    /// `out` past what it held is silence.
    ///
    /// [`decode`]: Decoder::decode
    pub fn decode_mono(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        out: &mut [f32],
    ) -> io::Result<()> {
        self.mono(packet, fec, out).map_err(|e| bad("decode", e))
    }

    /// [`decode_mono`](Self::decode_mono) for an audio thread: whether it decoded, no
    /// error made (its text was allocated there).
    pub fn decode_mono_quiet(&mut self, packet: Option<&[u8]>, fec: bool, out: &mut [f32]) -> bool {
        self.mono(packet, fec, out).is_ok()
    }

    fn mono(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        out: &mut [f32],
    ) -> Result<(), opusic_c::ErrorCode> {
        let stereo = self.stereo;
        let pcm = self.decode_coded(packet, fec, out.len())?;
        let n = if stereo { pcm.len() / 2 } else { pcm.len() };
        for (i, o) in out.iter_mut().enumerate() {
            *o = if i >= n {
                0.0
            } else if stereo {
                (pcm[2 * i] + pcm[2 * i + 1]) * 0.5
            } else {
                pcm[i]
            };
        }
        Ok(())
    }

    /// A frame into `l` and `r` (replaced), as [`decode`] says (`samples` for FEC or
    /// concealment); a mono stream on both sides.
    ///
    /// [`decode`]: Decoder::decode
    pub fn decode_stereo(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
        l: &mut Vec<f32>,
        r: &mut Vec<f32>,
    ) -> io::Result<()> {
        self.sides(packet, fec, samples, l, r)
            .map_err(|e| bad("decode", e))
    }

    /// [`decode_stereo`](Self::decode_stereo) for an audio thread: whether it decoded, no
    /// error made.
    pub fn decode_stereo_quiet(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
        l: &mut Vec<f32>,
        r: &mut Vec<f32>,
    ) -> bool {
        self.sides(packet, fec, samples, l, r).is_ok()
    }

    fn sides(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
        l: &mut Vec<f32>,
        r: &mut Vec<f32>,
    ) -> Result<(), opusic_c::ErrorCode> {
        let stereo = self.stereo;
        let pcm = self.decode_coded(packet, fec, samples)?;
        l.clear();
        r.clear();
        if stereo {
            for &[a, b] in pcm.as_chunks::<2>().0 {
                l.push(a);
                r.push(b);
            }
        } else {
            l.extend_from_slice(pcm);
            r.extend_from_slice(pcm);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ogg::packet_samples;

    /// Speech-like sound (a gliding voiced pitch, its level rising and falling) through
    /// the handset's coding; a lost frame rebuilt from the next packet's FEC comes back
    /// clearly closer to what was sent than one concealed; with FEC off the two are alike.
    #[test]
    fn voice_coding_round_trip() {
        const F20: usize = 960;
        let speech: Vec<f32> = (0..F20 * 60)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                let tau = 2.0 * std::f32::consts::PI;
                let pitch = 140.0 + 30.0 * (tau * 3.0 * t).sin();
                let v: f32 = (1..=12)
                    .map(|h| (tau * pitch * h as f32 * t).sin() / h as f32)
                    .sum();
                0.25 * v * (0.6 + 0.4 * (tau * 4.0 * t).sin())
            })
            .collect();
        let rms = |o: &[f32]| (o.iter().map(|v| v * v).sum::<f32>() / o.len() as f32).sqrt();
        let err =
            |a: &[f32], b: &[f32]| rms(&a.iter().zip(b).map(|(x, y)| x - y).collect::<Vec<_>>());
        // Each 10th frame from the 20th lost: its error rebuilt (FEC) and concealed, and
        // the packets' average size.
        let run = |loss: u8| {
            let mut enc = Encoder::new(EncoderConfig::handset(48_000, loss)).unwrap();
            let f = enc.frame(20);
            assert_eq!(f, F20);
            let packets: Vec<Vec<u8>> = speech
                .chunks(f)
                .map(|c| enc.encode(c).unwrap().to_vec())
                .collect();
            let avg = packets.iter().map(Vec::len).sum::<usize>() / packets.len();
            let mut clean = Decoder::new(false).unwrap();
            let mut fec = Decoder::new(false).unwrap();
            let mut plc = Decoder::new(false).unwrap();
            let (mut r, mut a, mut b) = (vec![0.0; f], vec![0.0; f], vec![0.0; f]);
            let (mut fec_err, mut plc_err) = (0.0, 0.0);
            let (mut out_level, mut in_level) = (0.0, 0.0);
            for (k, p) in packets.iter().enumerate() {
                clean.decode_mono(Some(p), false, &mut r).unwrap();
                if k >= 20 && k % 10 == 0 {
                    fec.decode_mono(Some(&packets[k + 1]), true, &mut a)
                        .unwrap();
                    plc.decode_mono(None, false, &mut b).unwrap();
                    fec_err += err(&a, &r);
                    plc_err += err(&b, &r);
                } else {
                    fec.decode_mono(Some(p), false, &mut a).unwrap();
                    plc.decode_mono(Some(p), false, &mut b).unwrap();
                }
                if k >= 10 {
                    out_level += rms(&r);
                    in_level += rms(&speech[k * f..(k + 1) * f]);
                }
            }
            // Coded speech comes back as loud as it went in.
            let ratio = out_level / in_level;
            assert!((0.8..1.25).contains(&ratio), "level out/in {ratio}");
            (fec_err, plc_err, avg)
        };
        // 24 kbit/s: about 60 bytes a frame, FEC out of the same budget.
        let (fec_err, plc_err, avg) = run(10);
        assert!((20..=150).contains(&avg), "{avg} bytes a frame");
        assert!(
            fec_err < 0.7 * plc_err,
            "FEC {fec_err} vs concealed {plc_err}"
        );
        let (fec_err, plc_err, avg) = run(0);
        assert!((20..=150).contains(&avg), "{avg} bytes a frame");
        assert!(
            (fec_err - plc_err).abs() < 0.01,
            "FEC off: {fec_err} vs {plc_err}"
        );
        let mut out = vec![0.0; F20];
        let mut enc = Encoder::new(EncoderConfig::handset(48_000, 10)).unwrap();
        let packet = enc.encode(&speech[..F20]).unwrap().to_vec();
        // Another rate codes too; one Opus can't take is refused.
        let at16 = Encoder::new(EncoderConfig::handset(16_000, 10)).unwrap();
        assert_eq!((at16.frame(20), at16.frame(10)), (320, 160));
        assert!(Encoder::new(EncoderConfig::handset(44_100, 10)).is_err());
        // A stereo stream comes out mono.
        let mut st = Decoder::new(true).unwrap();
        st.decode_mono(Some(packet.as_slice()), false, &mut out)
            .unwrap();
    }

    /// 10 and 20 ms packets say their own length, at any microphone rate, and a 10 ms
    /// packet decodes to 10 ms.
    #[test]
    fn a_packet_says_its_own_length() {
        for rate in [48_000, 16_000, 8_000] {
            let mut enc = Encoder::new(EncoderConfig::handset(rate, 10)).unwrap();
            for ms in [10, 20] {
                let pcm = vec![0.1f32; enc.frame(ms)];
                let p = enc.encode(&pcm).unwrap().to_vec();
                assert_eq!(
                    packet_samples(&p),
                    Some(48 * ms as usize),
                    "{rate} Hz {ms} ms"
                );
            }
        }
        let mut enc = Encoder::new(EncoderConfig::handset(48_000, 10)).unwrap();
        let tone: Vec<f32> = (0..480)
            .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let p = enc.encode(&tone).unwrap().to_vec();
        let mut dec = Decoder::new(false).unwrap();
        let mut out = vec![0.0; 480];
        dec.decode_mono(Some(&p), false, &mut out).unwrap();
        // Concealment of a 10 ms frame.
        dec.decode_mono(None, false, &mut out).unwrap();
        assert_eq!(packet_samples(&[]), None);
        // Code 3 with no count byte, and with 0 frames.
        assert_eq!(packet_samples(&[0x03]), None);
        assert_eq!(packet_samples(&[0x03, 0x00]), None);
        // CELT 2.5 ms, two frames (code 1): 5 ms.
        assert_eq!(packet_samples(&[(16 << 3) | 1]), Some(240));
    }

    /// The audio thread's decode: a packet Opus can't take is `None` (no error made), a
    /// good one its samples, as `decode` gives them.
    #[test]
    fn a_quiet_decode_gives_none_for_a_bad_packet() {
        let mut enc = Encoder::new(EncoderConfig::handset(48_000, 10)).unwrap();
        let p = enc.encode(&[0.1f32; 480]).unwrap().to_vec();
        let mut dec = Decoder::new(false).unwrap();
        // Code 3 with 0 frames: not a packet.
        assert!(dec.decode(Some(&[0x03, 0x00]), false, 480).is_err());
        assert!(dec.decode_quiet(Some(&[0x03, 0x00]), false, 480).is_none());
        assert_eq!(
            dec.decode_quiet(Some(&p), false, 480).map(<[f32]>::len),
            Some(480)
        );
    }

    /// The feed's encoder changes its packet length mid-stream without a new stream: one
    /// decoder takes it all, each packet the length asked when it was coded, and the tone
    /// comes through with no gap (no frame much quieter than the tone) across the change.
    #[test]
    fn the_feed_encoder_changes_its_frame_in_stream() {
        let tone: Vec<f32> = (0..48_000)
            .map(|i| 0.25 * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin())
            .collect();
        let mut enc = StreamEncoder::new(EncoderConfig::feed(96), 20).unwrap();
        assert_eq!(enc.frame_ms(), 20);
        let mut dec = Decoder::new(true).unwrap();
        let (mut l, mut r) = (Vec::new(), Vec::new());
        let mut lens = Vec::new();
        let mut rms_each = Vec::new();
        for (k, piece) in tone.chunks(4_800).enumerate() {
            // 100 ms pieces: 10 ms packets from the fourth on, 20 ms again from the seventh.
            match k {
                3 => enc.set_frame_ms(10),
                6 => enc.set_frame_ms(20),
                _ => {}
            }
            for p in enc.push(&[piece.to_vec(), piece.to_vec()]).unwrap() {
                lens.push(packet_samples(&p).unwrap());
                dec.decode_stereo(Some(p.as_slice()), false, 0, &mut l, &mut r)
                    .unwrap();
                assert_eq!(l.len(), *lens.last().unwrap());
                rms_each.push((l.iter().map(|v| v * v).sum::<f32>() / l.len() as f32).sqrt());
            }
        }
        assert!(lens.contains(&480) && lens.contains(&960), "{lens:?}");
        assert_eq!(lens.iter().sum::<usize>(), 48_000);
        // (The first frames hold the encoder's start.)
        for (i, v) in rms_each.iter().enumerate().skip(3) {
            assert!(*v > 0.12, "frame {i}: rms {v}");
        }
        // A lost frame is concealed (sound, not silence) and FEC asks give the length asked.
        dec.decode_stereo(None, false, 960, &mut l, &mut r).unwrap();
        assert_eq!(l.len(), 960);
        assert!(l.iter().any(|v| v.abs() > 0.01));
        // A mono stream through a stereo decoder: the same on both sides.
        let mut mono = Encoder::new(EncoderConfig::handset(48_000, 0)).unwrap();
        let p = mono.encode(&tone[..960]).unwrap().to_vec();
        dec.decode_stereo(Some(&p), false, 0, &mut l, &mut r)
            .unwrap();
        assert_eq!((l.len(), r.len()), (960, 960));
        assert!(r.iter().any(|v| v.abs() > 0.01), "sound on the right too");
    }

    /// Left stays left and right stays right through a feed's encoder: a tone of its own on
    /// each side comes out on that side alone.
    #[test]
    fn a_feeds_left_and_right_stay_apart() {
        let tone = |f: f32| -> Vec<f32> {
            (0..48_000)
                .map(|i| 0.25 * (i as f32 * 2.0 * std::f32::consts::PI * f / 48_000.0).sin())
                .collect()
        };
        let level = |x: &[f32], f: f32| -> f32 {
            let (mut re, mut im) = (0.0f32, 0.0f32);
            for (i, v) in x.iter().enumerate() {
                let a = i as f32 * 2.0 * std::f32::consts::PI * f / 48_000.0;
                re += v * a.cos();
                im += v * a.sin();
            }
            2.0 * (re * re + im * im).sqrt() / x.len() as f32
        };
        let mut enc = StreamEncoder::new(EncoderConfig::feed(96), 20).unwrap();
        let mut dec = Decoder::new(true).unwrap();
        let (mut l, mut r) = (Vec::new(), Vec::new());
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for p in enc.push(&[tone(500.0), tone(2_000.0)]).unwrap() {
            dec.decode_stereo(Some(p.as_slice()), false, 0, &mut l, &mut r)
                .unwrap();
            left.extend_from_slice(&l);
            right.extend_from_slice(&r);
        }
        assert_eq!((left.len(), right.len()), (48_000, 48_000));
        // (Past the encoder's start.)
        let (left, right) = (&left[9_600..], &right[9_600..]);
        assert!(level(left, 500.0) > 0.15, "{}", level(left, 500.0));
        assert!(level(right, 2_000.0) > 0.15, "{}", level(right, 2_000.0));
        assert!(level(left, 2_000.0) < 0.05, "{}", level(left, 2_000.0));
        assert!(level(right, 500.0) < 0.05, "{}", level(right, 500.0));
    }
}
