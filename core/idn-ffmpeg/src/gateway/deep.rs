//! Pictures above 8 bits, in memory or on the GPU, for the encoders of streams, recordings and
//! site links: whether a picture is one, what its colours are, and its samples in 16 bits.

use super::picture::Picture;
use crate::ffi::{Frame, Scaler};
use idn_open_protocol::api::TappedFrame;
use idn_open_protocol::color::{ColorConfig, Transfer};
#[cfg(feature = "gpu")]
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::{Plane, Plane16};
use std::sync::Arc;

/// How many bits a sample the video of a stream, a recording or a site link has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bits {
    /// 10 where the pictures have more than 8 and the other end takes it, else 8.
    #[default]
    Auto,
    /// 8 always (an HDR picture is brought to SDR).
    Eight,
    /// 10 wherever there is an encoder for it, for pictures of 8 bits too.
    Ten,
}

impl Bits {
    /// Its name in options: `auto`, `8` or `10`.
    pub fn name(self) -> &'static str {
        match self {
            Bits::Auto => "auto",
            Bits::Eight => "8",
            Bits::Ten => "10",
        }
    }

    /// The setting of a name.
    pub fn from_name(n: &str) -> Option<Self> {
        [Bits::Auto, Bits::Eight, Bits::Ten]
            .into_iter()
            .find(|b| b.name() == n)
    }

    /// Whether pictures that have more than 8 bits (`deep`) or not are to be 10-bit video.
    pub(crate) fn ten(self, deep: bool) -> bool {
        match self {
            Bits::Auto => deep,
            Bits::Eight => false,
            Bits::Ten => true,
        }
    }
}

/// Whether picture `f` has more than 8 bits a sample, in memory or on the GPU.
pub(super) fn is_deep(f: &TappedFrame) -> bool {
    #[cfg(feature = "gpu")]
    let gpu = f
        .gpu
        .as_ref()
        .is_some_and(|g| g.desc.depth == Depth::Sixteen);
    #[cfg(not(feature = "gpu"))]
    let gpu = false;
    gpu || f.precise.is_some()
}

/// The transfer of a picture whose colours are HDR.
pub(super) fn hdr_of(f: &TappedFrame) -> Option<Transfer> {
    Some(f.color.transfer).filter(|t| *t != Transfer::Sdr)
}

/// Whether video says the same of itself in the colours `a` and `b`: an encoder opened for
/// one takes pictures in the other.
pub(crate) fn same_colours(a: &ColorConfig, b: &ColorConfig) -> bool {
    a.matrix == b.matrix
        && a.limited == b.limited
        && a.transfer == b.transfer
        && a.primaries == b.primaries
}

/// What reads and scales pictures, kept between them.
pub(super) struct Kept16<'a> {
    pub(super) scaler: &'a mut Option<Scaler>,
    pub(super) scaled: &'a mut Option<Frame>,
    #[cfg(feature = "gpu")]
    pub(super) hand: Option<&'a idn_open_protocol::gpu::GpuHandIn>,
    #[cfg(feature = "gpu")]
    pub(super) down: &'a idn_open_protocol::gpu::ReadBuffers,
}

/// `f`'s Y, Cb and Cr in 16 bits at `size`: its own planes above 8 bits, those read back from
/// the GPU, or its 8-bit ones (each value v as v × 256). Made once for all the gateway's
/// encodes. `None`: its samples are nowhere they can be had.
pub(super) fn planes16(
    f: &Picture,
    size: (usize, usize),
    kept: Kept16<'_>,
) -> Option<Result<Arc<Vec<Plane16>>, String>> {
    let own = (f.width, f.height);
    let whole = match &f.precise {
        Some(p) => p.clone(),
        None if f.planes.has_samples() => {
            let made = f.made.sixteen.get(own, || {
                let wide = f.planes.made().iter().take(3).map(widened).collect();
                Ok(as_422(wide, f.width))
            });
            match made {
                Ok(p) => p,
                Err(e) => return Some(Err(e)),
            }
        }
        #[cfg(feature = "gpu")]
        None => {
            let (pic, hand) = (f.gpu.as_ref()?, kept.hand?);
            let made = f.made.sixteen.get(own, || {
                let sizes = f.planes.sizes();
                let data = pic.read_planes16_kept(hand, kept.down)?;
                let planes = sizes.into_iter().zip(data).take(3);
                let planes = planes.map(|((width, height), data)| Plane16 {
                    width,
                    height,
                    data,
                });
                Ok(as_422(planes.collect(), f.width))
            });
            match made {
                Ok(p) => p,
                Err(e) => return Some(Err(e)),
            }
        }
        #[cfg(not(feature = "gpu"))]
        None => return None,
    };
    if size == own {
        return Some(Ok(whole));
    }
    Some(f.made.sixteen.get(size, || {
        crate::encode::scale_p216(&whole, size, kept.scaler, kept.scaled)
    }))
}

/// An 8-bit plane in 16 bits: the same picture.
pub(crate) fn widened(p: &Plane) -> Plane16 {
    crate::encode::sixteen(p)
}

/// Planes of a picture `width` wide with Cb and Cr of half its width, as encoders of 10 bits
/// take them: those of 4:4:4 averaged in pairs, others as they are.
pub(crate) fn as_422(mut planes: Vec<Plane16>, width: usize) -> Vec<Plane16> {
    let half = width.div_ceil(2);
    for p in planes.iter_mut().skip(1).filter(|p| p.width > half) {
        let rows = p.data.chunks(p.width.max(1));
        let data = rows
            .flat_map(|row| {
                row.chunks(2).map(|pair| {
                    let sum: u32 = pair.iter().map(|&v| u32::from(v)).sum();
                    let n = pair.len() as u32;
                    ((sum + n / 2) / n) as u16
                })
            })
            .collect();
        *p = Plane16 {
            width: half,
            height: p.height,
            data,
        };
    }
    planes
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::shq::Fourcc;

    fn plane(width: usize, height: usize, v: u8) -> Plane {
        Plane {
            width,
            height,
            data: vec![v; width * height],
        }
    }

    fn made(f: &Picture, size: (usize, usize)) -> Arc<Vec<Plane16>> {
        let (mut scaler, mut scaled) = (None, None);
        #[cfg(feature = "gpu")]
        let down = Default::default();
        let kept = Kept16 {
            scaler: &mut scaler,
            scaled: &mut scaled,
            #[cfg(feature = "gpu")]
            hand: None,
            #[cfg(feature = "gpu")]
            down: &down,
        };
        planes16(f, size, kept).expect("samples").expect("made")
    }

    #[test]
    fn the_settings_names_are_read_as_written() {
        for b in [Bits::Auto, Bits::Eight, Bits::Ten] {
            assert_eq!(Bits::from_name(b.name()), Some(b));
        }
        assert_eq!(Bits::from_name("12"), None);
        let ten = |b: Bits| (b.ten(false), b.ten(true));
        assert_eq!(ten(Bits::Auto), (false, true));
        assert_eq!(ten(Bits::Eight), (false, false));
        assert_eq!(ten(Bits::Ten), (true, true));
    }

    /// A picture's own 16-bit planes go as they are, the same memory; an 8-bit one is the same
    /// picture in 16, made once; 4:4:4 comes as 4:2:2.
    #[test]
    fn a_picture_in_16_bits_is_the_same_picture() {
        let frame = |layout, planes: Vec<Plane>| {
            TappedFrame::picture(layout, 64, 36, Arc::new(planes), (30, 1), 0, 0)
        };
        let s422 = || vec![plane(64, 36, 100), plane(32, 36, 50), plane(32, 36, 200)];
        let plain = Picture::from(frame(Fourcc::Shq2, s422()));
        assert!(!is_deep(&plain));
        let got = made(&plain, (64, 36));
        let back: Vec<Plane> = got.iter().map(Plane16::to_8bit).collect();
        assert_eq!(back, s422());
        assert!(Arc::ptr_eq(&got, &made(&plain, (64, 36))), "made once");
        let small = made(&plain, (32, 18));
        assert_eq!((small[0].width, small[0].height), (32, 18));

        let mut f = frame(Fourcc::Shq2, s422());
        f.precise = Some(Arc::new(s422().iter().map(widened).collect()));
        let own = f.precise.clone().expect("just set");
        let deep = Picture::from(f);
        assert!(is_deep(&deep));
        assert!(Arc::ptr_eq(&own, &made(&deep, (64, 36))));

        let s444 = vec![plane(64, 36, 100), plane(64, 36, 50), plane(64, 36, 200)];
        let got = made(&Picture::from(frame(Fourcc::Shq4, s444)), (64, 36));
        let back: Vec<Plane> = got.iter().map(Plane16::to_8bit).collect();
        assert_eq!(back, s422());
    }

    /// What a screen's white is isn't in the video; the rest is.
    #[test]
    fn colours_differ_by_what_video_says() {
        let a = ColorConfig::default();
        let white = ColorConfig {
            sdr_white_nits: 80.0,
            ..a
        };
        let pq = ColorConfig {
            transfer: Transfer::Pq,
            ..a
        };
        assert!(same_colours(&a, &white));
        assert!(!same_colours(&a, &pq));
    }
}
