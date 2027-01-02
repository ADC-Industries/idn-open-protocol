//! A far source's video decoded here, by the input's rule ([`Decoding`]): three keyframes in
//! a row failed on the GPU move it to software; one software can't decode either is said
//! once, then its errors are only counted.

use super::media::NoDecoder;
use super::*;
use idn_open_protocol::codec::{Decoded, Decoding, Failed, line_refused};
use idn_open_protocol::link::site_media::VideoMsg;

/// The decoder of a source's video, and how it went over the decoders opened for it.
#[derive(Default)]
pub(super) struct FarVideo {
    decoder: Option<(Codec, Box<dyn VideoDecoder>)>,
    decoding: Decoding,
    no_decoder: NoDecoder<Codec>,
    /// An open decoder starts at a keyframe, as after an error.
    started: bool,
    /// Why nothing decodes it, and when that was last said to the far side.
    cant: Option<(String, Instant)>,
}

/// What came of an access unit ([`FarVideo::unit`]).
#[derive(Default)]
pub(super) struct Got {
    /// It went to the decoder.
    pub fed: bool,
    pub pictures: Vec<Decoded>,
    pub said: Vec<Said>,
    /// Failures of the decoder, or of converting its pictures.
    pub errors: u64,
}

/// Something to say about a source's video.
#[derive(Debug, PartialEq)]
pub(super) enum Said {
    Log(String),
    /// It can't be decoded here ([`Session::cant_decode`]).
    Cant {
        why: String,
        first: bool,
    },
    /// It can again.
    Over,
    /// A keyframe is needed.
    Keyframe,
}

impl FarVideo {
    /// One access unit through the decoder, opened with `ff` as needed.
    pub fn unit(&mut self, ff: &dyn DecoderFactory, v: &VideoMsg<'_>, now: Instant) -> Got {
        let mut got = Got::default();
        if self.decoder.as_ref().is_none_or(|(c, _)| *c != v.codec)
            && (self.no_decoder.waits(&v.codec, now) || !self.open(ff, v, now, &mut got))
        {
            return got;
        }
        if !self.started && !v.keyframe {
            return got;
        }
        self.started = true;
        got.fed = true;
        if v.keyframe {
            self.decoding.keyframe();
        }
        let mut next = self.decode(v);
        loop {
            next = match next {
                Ok(None) => return got,
                Ok(Some(p)) => {
                    self.decoding.picture_out();
                    if self.cant.take().is_some() {
                        got.said.push(Said::Over);
                    }
                    got.pictures.push(p);
                    self.poll()
                }
                Err(e) => {
                    if !self.failed(ff, v, &e, now, &mut got) {
                        return got;
                    }
                    self.decode(v)
                }
            };
        }
    }

    /// Opens the decoder for `v`'s codec: on the GPU where it can, or in software once the
    /// GPU failed this video. Whether it opened (else said).
    fn open(
        &mut self,
        ff: &dyn DecoderFactory,
        v: &VideoMsg<'_>,
        now: Instant,
        got: &mut Got,
    ) -> bool {
        self.started = false;
        self.decoder = None;
        self.decoding.about(v.codec);
        let opened = if self.decoding.software() {
            ff.open_software(v.codec)
        } else {
            ff.open(v.codec)
        };
        match opened {
            Ok(mut d) => {
                // (More than 8 bits as they come; a decoder that can't gives 8.)
                d.keep_depth(true);
                self.decoder = Some((v.codec, d));
            }
            Err(e) => {
                got.said.push(Said::Cant {
                    why: format!("no {} decoder here: {e}", v.codec.name()),
                    first: self.no_decoder.failed(v.codec, now),
                });
                return false;
            }
        }
        if self.no_decoder.opened() {
            got.said.push(Said::Over);
            // (In the middle of a group: not left to wait for its end.)
            if !v.keyframe {
                got.said.push(Said::Keyframe);
            }
        }
        true
    }

    fn decode(&mut self, v: &VideoMsg<'_>) -> io::Result<Option<Decoded>> {
        let Some((_, d)) = self.decoder.as_mut() else {
            return Ok(None);
        };
        let r = d.decode(v.data, v.keyframe, v.pts);
        // It found the GPU can't and went on in software: the source's next decoder (after a
        // damaged picture) isn't tried on the GPU again.
        if d.gpu_refused() {
            self.decoding.stay_in_software();
        }
        r
    }

    /// A picture the decoder finished without new input.
    fn poll(&mut self) -> io::Result<Option<Decoded>> {
        match self.decoder.as_mut() {
            Some((_, d)) => d.poll(),
            None => Ok(None),
        }
    }

    /// The decoder failed (`e`) at `v`, or a picture of its couldn't be converted (one that
    /// decodes and can't be converted counted as a success, and never left the GPU). Whether
    /// `v` is to be decoded again, in the software decoder opened instead.
    fn failed(
        &mut self,
        ff: &dyn DecoderFactory,
        v: &VideoMsg<'_>,
        e: &io::Error,
        now: Instant,
        got: &mut Got,
    ) -> bool {
        got.errors += 1;
        self.started = false;
        let in_software = self
            .decoding
            .in_software(self.decoder.as_ref().map(|(_, d)| &**d));
        let name = v.codec.name();
        let what = || format!("{name} {}x{}", v.width, v.height);
        match self.decoding.failed(in_software) {
            Failed::Wait => {
                self.decoder = None;
                got.said.push(Said::Log(format!(
                    "{}: decode failed ({e}); asking for a keyframe",
                    what()
                )));
                got.said.push(Said::Keyframe);
            }
            Failed::LeaveGpu => {
                self.decoder = None;
                got.said.push(Said::Log(line_refused(name, e)));
                if !v.keyframe {
                    got.said.push(Said::Keyframe);
                } else if self.open(ff, v, now, got) {
                    // The same keyframe again: otherwise nothing shows until the next one.
                    self.started = true;
                    self.decoding.keyframe();
                    return true;
                }
            }
            // The decoder is kept (a new one fails the same way, and says it opened), and no
            // keyframe asked for: each would be one more that fails. The source's own, every
            // few seconds, are tried.
            Failed::Cant => {
                let why = format!("{}: this video can't be decoded here ({e})", what());
                self.cant = Some((why.clone(), now));
                got.said.push(Said::Cant { why, first: true });
            }
            // Said again only for the status, which forgets one not said for a while.
            Failed::StillCant => {
                if let Some((why, at)) = self.cant.as_mut()
                    && now.saturating_duration_since(*at) >= REFUSED_RETRY
                {
                    *at = now;
                    got.said.push(Said::Cant {
                        why: why.clone(),
                        first: false,
                    });
                }
            }
        }
        false
    }
}
