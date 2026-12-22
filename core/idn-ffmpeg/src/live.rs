//! A source's pictures encoded live for a remote viewer: browser viewing (WHEP), the site
//! link (R.18) and remote support (SM.10.3) all do the same steps here. The picture is
//! fitted to an even size, the encoder opened (again) for a new size or rate by the one
//! chain every encoder uses (`encode::open_video_encoder`: the machine's CPU/GPU setting),
//! the planes scaled where needed, and an encoder that errs dropped and opened again with
//! a keyframe; failures in a row are counted, and too many end the caller's stream. The
//! callers keep only their transport and their rate policy.
//!
//! What comes out is BT.709 SDR, limited range, as the encoders label it: a picture in
//! other colours (a BT.601 file, an HDR camera) is converted first ([`to_bt709`]).

use crate::encode::{Need, Side, open_video_encoder};
use crate::failures::FailureRun;
use crate::ffi::{Frame, Scaler};
use crate::{Backend, Ffmpeg};
use idn_open_protocol::codec::{Codec, Encoded, EncoderConfig, VideoEncoder};
use idn_open_protocol::color::{ColorConfig, is_bt709, to_bt709};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::io;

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
    codec: Codec,
    /// For the log: `view: CAM-1`.
    name: String,
    enc: Option<Box<dyn VideoEncoder>>,
    /// The open encoder's size.
    size: (usize, usize),
    backend: Option<Backend>,
    scaler: Option<Scaler>,
    scaled: Option<Frame>,
    /// The largest picture encoded (width, height): a larger one is scaled down to fit.
    max: Option<(usize, usize)>,
    failures: FailureRun,
    /// A keyframe owed (asked for while the picture was lost, or after a reopen).
    key: bool,
}

impl LiveEncoder {
    pub(crate) fn new(codec: Codec, name: &str) -> Self {
        LiveEncoder {
            codec,
            name: name.to_owned(),
            enc: None,
            size: (0, 0),
            backend: None,
            scaler: None,
            scaled: None,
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
        if self.enc.is_none() || self.size != size {
            let fps = (p.fps.0.max(1), p.fps.1.max(1));
            let cfg = EncoderConfig {
                codec: self.codec,
                width: size.0,
                height: size.1,
                frame_rate: fps,
                bitrate: bitrate(size),
                // Two seconds between keyframes; a viewer joining asks for one.
                keyframe_interval: (fps.0.saturating_mul(2) / fps.1).max(1),
            };
            // H.264 whatever the machine has (idn-remote.md X.12.6); other codecs as
            // files and streams take them.
            let need = Need {
                global_header: false,
                must_have: self.codec == Codec::H264,
            };
            match open_video_encoder(ff, &cfg, Side::Any, need) {
                Ok((e, b, _)) => {
                    if self.backend != Some(b) {
                        log(&format!(
                            "{}: {} on {} at {:.1} Mbit/s",
                            self.name,
                            self.codec.name(),
                            b.label(),
                            cfg.bitrate as f64 / 1e6
                        ));
                    }
                    self.enc = Some(Box::new(e));
                    self.size = size;
                    self.backend = Some(b);
                }
                Err(e) => {
                    self.enc = None;
                    self.key = true;
                    self.fail(&e, "opening the encoder")?;
                    return Ok(None);
                }
            }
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
