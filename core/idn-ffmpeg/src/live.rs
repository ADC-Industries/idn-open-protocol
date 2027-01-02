//! A source's pictures encoded live for a remote viewer: browser viewing (WHEP), the site
//! link (R.18) and remote support (SM.10.3) all do the same steps here. The picture is
//! fitted to an even size, the encoder opened (again) for a new size or rate by the one
//! chain every encoder uses (`encode::open_video_encoder`: the machine's CPU/GPU setting),
//! the planes scaled where needed, and an encoder that errs dropped and opened again with
//! a keyframe; failures in a row are counted, and too many end the caller's stream. The
//! callers keep only their transport and their rate policy.
//!
//! What comes out is BT.709 SDR, limited range, as the encoders label it: a picture in
//! other colours (a BT.601 file, an HDR camera) is converted first ([`to_bt709`]). A viewer
//! that takes more (the far end of a site link) can have 10-bit video in the picture's own
//! colours ([`LiveEncoder::encode16`]).

use crate::encode::{Need, Side, open_video_encoder, scale_p216};
use crate::failures::FailureRun;
use crate::ffi::{Frame, Scaler};
use crate::gateway::{as_422, same_colours, widened};
use crate::{Backend, Ffmpeg};
use idn_open_protocol::codec::{Codec, Encoded, EncoderConfig, VideoEncoder};
use idn_open_protocol::color::{ColorConfig, is_bt709, to_bt709};
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::{Fourcc, Plane, Plane16};
use std::io;

/// A 10-bit encoder that fails this many pictures in a row is given up: the next codec's
/// turn, or 8 bits.
const TEN_BIT_ERRORS: u32 = 3;

/// A picture to encode.
pub(crate) struct LivePicture<'a> {
    pub planes: &'a [Plane],
    pub layout: Fourcc,
    pub width: usize,
    pub height: usize,
    /// Frames a second (numerator, denominator).
    pub fps: (u32, u32),
    /// What its samples are (an input's [`VideoIn::rgb`]).
    ///
    /// [`VideoIn::rgb`]: idn_open_protocol::input::VideoIn::rgb
    pub color: ColorConfig,
}

/// One stream's encoder, kept picture after picture.
pub(crate) struct LiveEncoder {
    /// The codecs of its video, the first that opens taken (never none).
    codecs: Vec<Codec>,
    /// Those of its 10-bit video; none: 8 bits only.
    ten: Vec<Codec>,
    /// The open encoder's codec.
    codec: Codec,
    /// The open encoder makes 10-bit video, in these colours.
    deep: Option<ColorConfig>,
    /// Pictures in a row it failed.
    ten_errors: u32,
    /// For the log: `view: CAM-1`.
    name: String,
    enc: Option<Box<dyn VideoEncoder>>,
    /// The open encoder's size.
    size: (usize, usize),
    backend: Option<Backend>,
    /// The encoder last said in the log: whose, of which codec, whether of 10 bits.
    said: Option<(Backend, Codec, bool)>,
    scaler: Option<Scaler>,
    scaled: Option<Frame>,
    scaler16: Option<Scaler>,
    scaled16: Option<Frame>,
    /// The largest picture encoded (width, height): a larger one is scaled down to fit.
    max: Option<(usize, usize)>,
    failures: FailureRun,
    /// A keyframe owed (asked for while the picture was lost, or after a reopen).
    key: bool,
}

impl LiveEncoder {
    pub(crate) fn new(codec: Codec, name: &str) -> Self {
        LiveEncoder {
            codecs: vec![codec],
            ten: Vec::new(),
            codec,
            deep: None,
            ten_errors: 0,
            name: name.to_owned(),
            enc: None,
            size: (0, 0),
            backend: None,
            said: None,
            scaler: None,
            scaled: None,
            scaler16: None,
            scaled16: None,
            max: None,
            failures: FailureRun::default(),
            key: true,
        }
    }

    /// The size a `w` × `h` picture is encoded at: even sides (4:2:0 encoders take no
    /// odd ones), a pixel down where odd.
    pub(crate) fn size_for(w: usize, h: usize) -> (usize, usize) {
        crate::gateway::fit(w, h, None)
    }

    /// Pictures larger than `max` (width, height) are scaled down to fit inside it from
    /// the next one on (the encoder opens again at the new size); `None`: none is.
    pub(crate) fn set_max(&mut self, max: Option<(usize, usize)>) {
        self.max = max;
    }

    /// The size this encoder encodes a `w` × `h` picture at: inside its largest, even
    /// sides.
    pub(crate) fn size_of(&self, w: usize, h: usize) -> (usize, usize) {
        crate::gateway::fit(w, h, self.max)
    }

    /// Opened again for the next picture (a new rate).
    pub(crate) fn reopen(&mut self) {
        self.enc = None;
    }

    /// Its video from the next picture on is in the first of `codecs` that opens (never
    /// none), that of [`encode16`](Self::encode16) in the first of `ten`.
    pub(crate) fn set_codecs(&mut self, codecs: Vec<Codec>, ten: Vec<Codec>) {
        debug_assert!(!codecs.is_empty());
        self.enc = None;
        (self.codecs, self.ten) = (codecs, ten);
    }

    /// The codec of the video it last gave.
    pub(crate) fn codec(&self) -> Codec {
        self.codec
    }

    /// Whether there is a codec left for 10-bit video.
    pub(crate) fn takes_ten(&self) -> bool {
        !self.ten.is_empty()
    }

    /// The encoder in use, once one is open.
    pub(crate) fn backend(&self) -> Option<Backend> {
        self.backend
    }

    /// Encodes `p` (`force`: a keyframe now) at `pts`. `bitrate` gives the rate for an
    /// encoder opened at a size (only called then). `Ok(None)`: this picture dropped (an
    /// error, logged once a run, or nothing to encode); `Err`: too many failures in a row.
    pub(crate) fn encode(
        &mut self,
        ff: &Ffmpeg,
        p: &LivePicture<'_>,
        bitrate: impl FnOnce((usize, usize)) -> u64,
        pts: i64,
        force: bool,
    ) -> io::Result<Option<Vec<Encoded>>> {
        let size = self.size_of(p.width, p.height);
        if size.0 == 0 || size.1 == 0 {
            return Ok(None);
        }
        let force = force || std::mem::take(&mut self.key);
        if (self.enc.is_none() || self.size != size || self.deep.is_some())
            && !self.open(ff, size, p.fps, None, bitrate(size))?
        {
            return Ok(None);
        }
        let scaled = if size == (p.width, p.height) {
            None
        } else {
            match crate::gateway::scale_planes(
                p.planes,
                p.layout,
                size.0,
                size.1,
                &mut self.scaler,
                &mut self.scaled,
            ) {
                Ok(planes) => Some(planes),
                Err(e) => {
                    self.key |= force;
                    self.fail(&e, "scaling")?;
                    return Ok(None);
                }
            }
        };
        // (After the scaling: fewer samples to convert.)
        let ready = if is_bt709(&p.color) {
            scaled
        } else {
            let planes = scaled.as_deref().unwrap_or(p.planes);
            Some(to_bt709(planes, size.0, size.1, p.layout, &p.color))
        };
        let planes = ready.as_deref().unwrap_or(p.planes);
        let out = self
            .enc
            .as_mut()
            .expect("opened above")
            .encode(planes, p.layout, pts, force);
        match out {
            Ok(out) => {
                self.failures.ok();
                Ok(Some(out))
            }
            // This picture dropped and the encoder opened again for the next (with a
            // keyframe): one codec error doesn't end the stream.
            Err(e) => {
                self.enc = None;
                self.key = true;
                self.fail(&e, "encoding")?;
                Ok(None)
            }
        }
    }

    /// As [`encode`](Self::encode) for 10-bit video, in the picture's own colours: from its
    /// 16-bit planes (`precise`: Y, Cb, Cr, and alpha, left out), or its 8-bit ones where it
    /// has no others (the same picture). Only while there is a codec for it
    /// ([`takes_ten`](Self::takes_ten)): once none of them opens, or the encoder fails several
    /// times in a row, there isn't.
    pub(crate) fn encode16(
        &mut self,
        ff: &Ffmpeg,
        p: &LivePicture<'_>,
        precise: Option<&[Plane16]>,
        bitrate: impl FnOnce((usize, usize)) -> u64,
        pts: i64,
        force: bool,
    ) -> io::Result<Option<Vec<Encoded>>> {
        let size = self.size_of(p.width, p.height);
        if size.0 == 0 || size.1 == 0 {
            return Ok(None);
        }
        let force = force || std::mem::take(&mut self.key);
        let same = self.deep.is_some_and(|c| same_colours(&c, &p.color));
        if (self.enc.is_none() || self.size != size || !same)
            && !self.open(ff, size, p.fps, Some(p.color), bitrate(size))?
        {
            return Ok(None);
        }
        let half = p.width.div_ceil(2);
        let made: Vec<Plane16>;
        let whole = match precise.and_then(|v| v.get(..3)) {
            Some(v) if v[1].width <= half => v,
            Some(v) => {
                made = as_422(v.to_vec(), p.width);
                &made[..]
            }
            None => {
                made = as_422(p.planes.iter().take(3).map(widened).collect(), p.width);
                &made[..]
            }
        };
        let scaled = if size == (p.width, p.height) {
            None
        } else {
            match scale_p216(whole, size, &mut self.scaler16, &mut self.scaled16) {
                Ok(planes) => Some(planes),
                Err(e) => {
                    self.key |= force;
                    self.fail(&e, "scaling")?;
                    return Ok(None);
                }
            }
        };
        let planes = scaled.as_deref().unwrap_or(whole);
        let out = self
            .enc
            .as_mut()
            .expect("opened above")
            .encode16(planes, pts, force);
        match out {
            Ok(out) => {
                self.failures.ok();
                self.ten_errors = 0;
                Ok(Some(out))
            }
            Err(e) => {
                self.enc = None;
                self.key = true;
                self.fail(&e, "encoding")?;
                self.ten_errors += 1;
                if self.ten_errors >= TEN_BIT_ERRORS {
                    self.ten_errors = 0;
                    self.no_ten(&e);
                }
                Ok(None)
            }
        }
    }

    /// Opens the encoder for pictures of `size`: of 10-bit video in the colours `deep`, or of
    /// 8 bits in BT.709 SDR; the first of its codecs that opens, those before it given up.
    /// Whether one did (else this picture is dropped).
    fn open(
        &mut self,
        ff: &Ffmpeg,
        size: (usize, usize),
        fps: (u32, u32),
        deep: Option<ColorConfig>,
        bitrate: u64,
    ) -> io::Result<bool> {
        let fps = (fps.0.max(1), fps.1.max(1));
        loop {
            let codecs = if deep.is_some() {
                &self.ten
            } else {
                &self.codecs
            };
            let Some(&codec) = codecs.first() else {
                // (No codec of 10 bits is left: the caller goes on in 8.)
                self.key = true;
                return Ok(false);
            };
            let mut cfg = EncoderConfig {
                codec,
                width: size.0,
                height: size.1,
                frame_rate: fps,
                bitrate,
                // Two seconds between keyframes; a viewer joining asks for one.
                keyframe_interval: (fps.0.saturating_mul(2) / fps.1).max(1),
                ..Default::default()
            };
            if let Some(color) = deep {
                (cfg.color, cfg.depth) = (color, Depth::Sixteen);
            }
            // H.264 whatever the machine has (idn-node.md §N.13); other codecs as
            // files and streams take them.
            let need = Need {
                global_header: false,
                must_have: codec == Codec::H264,
                at_leisure: false,
            };
            match open_video_encoder(ff, &cfg, Side::Any, need) {
                Ok((e, b, _)) => {
                    if self.said != Some((b, codec, deep.is_some())) {
                        log(&format!(
                            "{}: {}{} on {} at {:.1} Mbit/s",
                            self.name,
                            if deep.is_some() { "10-bit " } else { "" },
                            codec.name(),
                            b.label(),
                            cfg.bitrate as f64 / 1e6
                        ));
                        self.said = Some((b, codec, deep.is_some()));
                    }
                    self.enc = Some(Box::new(e));
                    self.size = size;
                    self.backend = Some(b);
                    (self.codec, self.deep) = (codec, deep);
                    return Ok(true);
                }
                Err(e) if deep.is_some() => self.no_ten(&e),
                Err(e) if self.codecs.len() > 1 => {
                    self.codecs.remove(0);
                    log(&format!(
                        "{}: {e}: {} instead",
                        self.name,
                        self.codecs[0].name()
                    ));
                }
                Err(e) => {
                    self.enc = None;
                    self.key = true;
                    self.fail(&e, "opening the encoder")?;
                    return Ok(false);
                }
            }
        }
    }

    /// The first codec of 10-bit video given up for `why`: the next one's turn, or 8 bits.
    fn no_ten(&mut self, why: &io::Error) {
        if self.ten.is_empty() {
            return;
        }
        let was = self.ten.remove(0);
        let next = match self.ten.first() {
            Some(c) => format!("10-bit {}", c.name()),
            None => "8 bits".to_owned(),
        };
        log(&format!(
            "{}: no 10-bit {} ({why}): {next} instead",
            self.name,
            was.name()
        ));
    }

    fn fail(&mut self, e: &io::Error, doing: &str) -> io::Result<()> {
        if self.failures.failed(e)? {
            log(&format!("{}: {doing}: {e}", self.name));
        }
        Ok(())
    }
}

fn log(m: &str) {
    idn_open_protocol::log::log(m);
}

#[cfg(test)]
mod tests;
