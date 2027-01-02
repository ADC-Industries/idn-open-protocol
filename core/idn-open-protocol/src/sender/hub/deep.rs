//! Pictures above 8 bits for the shared encoders (§E.18.3): whether the source's are, what an
//! encoder is given for a receiver, and an encoder's picture in 16 bits.

use super::*;
use crate::codec::Codec;
use crate::color::ColorConfig;
use crate::picture::Depth;
use crate::shq::Plane16;
use std::sync::atomic::AtomicUsize;

/// A source that had pictures above 8 bits has gone over to 8 after this many of those in a
/// row: a few between others (a still, a logo's cut) don't take its receivers from one encoder
/// to another and back.
pub(in crate::sender) const PLAIN_AFTER: usize = 30;

/// Whether the source's own pictures have more than 8 bits a sample, as last seen. Kept for
/// the whole output: a receiver on an encoder gets no picture that says it.
#[derive(Default)]
pub(in crate::sender) struct Deep {
    deep: AtomicBool,
    /// Pictures of 8 bits in a row since.
    plain: AtomicUsize,
}

impl Deep {
    /// Notes the output's next picture: more than 8 bits at once, 8 bits after
    /// [`PLAIN_AFTER`] of them. (A picture that came compressed alone says nothing.)
    pub(in crate::sender) fn note(&self, f: &MediaFrame) {
        if f.width == 0 || f.planes.is_empty() || f.hx_video.is_some() {
            return;
        }
        if is_deep(f) {
            self.plain.store(0, Ordering::Relaxed);
            self.deep.store(true, Ordering::Relaxed);
        } else if self.now() && self.plain.fetch_add(1, Ordering::Relaxed) + 1 >= PLAIN_AFTER {
            self.plain.store(0, Ordering::Relaxed);
            self.deep.store(false, Ordering::Relaxed);
        }
    }

    pub(in crate::sender) fn now(&self) -> bool {
        self.deep.load(Ordering::Relaxed)
    }
}

/// Whether picture `f` has more than 8 bits a sample, in memory or on the GPU.
pub(in crate::sender) fn is_deep(f: &MediaFrame) -> bool {
    #[cfg(feature = "gpu")]
    let gpu = f
        .gpu
        .as_ref()
        .is_some_and(|g| g.desc.depth == Depth::Sixteen);
    #[cfg(not(feature = "gpu"))]
    let gpu = false;
    gpu || f.precise.is_some()
}

impl CodecHub {
    /// [`EncKey::depth_for`] with this output's source and encoders. The source's own
    /// compressed pictures are passed on whatever this machine encodes: they are for the
    /// receivers that decode their depth.
    pub(in crate::sender) fn depth_for(&self, wn: &Wants, codec: Codec) -> Depth {
        let deep = self.deep.now();
        if deep && codec != Codec::H264 && self.passes_to(wn) && self.passing() == Some(codec) {
            return wn.codec_depth;
        }
        EncKey::depth_for(wn, codec, deep, &*self.out.encoder)
    }

    /// Whether the source's own compressed pictures may be passed on to a receiver that wants
    /// `wn`, by their depth: they have the source's.
    pub(in crate::sender) fn passes_to(&self, wn: &Wants) -> bool {
        wn.codec_depth == Depth::Sixteen || !self.deep.now()
    }
}

/// Whether video of the colours `a` and `b` says the same of itself: an encoder opened for one
/// may be given pictures in the other.
pub(super) fn same_colours(a: &ColorConfig, b: &ColorConfig) -> bool {
    a.matrix == b.matrix
        && a.limited == b.limited
        && a.transfer == b.transfer
        && a.primaries == b.primaries
}

/// `f`'s Y, Cb and Cr in 16 bits at `w` × `h` for an encoder of 10-bit video: its own planes
/// above 8 bits, else its 8-bit ones, each value v as v × 256 (4:4:4 brought to 4:2:2: encoders
/// take no more colour).
pub(super) fn planes16(f: &MediaFrame, (w, h): (usize, usize)) -> Arc<Vec<Plane16>> {
    let smaller = (w, h) != (f.width, f.height);
    if let Some(p) = &f.precise {
        if !smaller {
            return p.clone();
        }
        return Arc::new(
            p.iter()
                .zip(scaled_sizes(f, w, h))
                .map(|(p, (nw, nh))| crate::scale::area16(p, nw as usize, nh as usize))
                .collect(),
        );
    }
    let made;
    let planes: &[Plane] = if smaller {
        made = scaled(f, w, h);
        &made
    } else {
        f.planes.made()
    };
    let cw = w.div_ceil(2);
    Arc::new(
        planes
            .iter()
            .take(3)
            .enumerate()
            .map(|(i, p)| {
                if i > 0 && p.width > cw {
                    widened(&crate::scale::area(p, cw, p.height))
                } else {
                    widened(p)
                }
            })
            .collect(),
    )
}

/// An 8-bit plane in 16 bits: the same picture.
fn widened(p: &Plane) -> Plane16 {
    Plane16 {
        width: p.width,
        height: p.height,
        data: p.data.iter().map(|&v| u16::from(v) << 8).collect(),
    }
}
