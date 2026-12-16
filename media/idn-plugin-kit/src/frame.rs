//! A host's pictures and sound as plain types, and how a received picture is handed to a
//! host: its plane layout, colour space, range and transfer, tone-mapped here or not.

use idn_open_protocol::ext::ColorInfo;
use idn_open_protocol::shq::{Fourcc, Picture};

/// A picture's plane layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Y'CbCr 4:2:0, three planes.
    I420,
    /// Y'CbCr 4:2:2, three planes.
    I422,
    /// Y'CbCr 4:4:4, three planes.
    I444,
    /// Y'CbCr 4:2:0 with alpha, four planes.
    I42A,
    /// Y'CbCr 4:4:4 with alpha, four planes.
    Yuva,
    /// RGBA, one plane of 4 bytes a pixel.
    Rgba,
}

impl PixelFormat {
    /// Its name, for the log.
    pub fn name(self) -> &'static str {
        match self {
            PixelFormat::I420 => "I420",
            PixelFormat::I422 => "I422",
            PixelFormat::I444 => "I444",
            PixelFormat::I42A => "I42A",
            PixelFormat::Yuva => "YUVA",
            PixelFormat::Rgba => "RGBA",
        }
    }
}

/// A picture's colour space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSpace {
    Bt601,
    Bt709,
    /// BT.2100 with PQ (HDR).
    Bt2100Pq,
    /// BT.2100 with HLG (HDR).
    Bt2100Hlg,
    /// sRGB (a picture tone-mapped here).
    Srgb,
}

/// A picture's sample range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Limited ("video") range: Y 16–235.
    Partial,
    Full,
}

/// A picture's transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    /// SDR: the colour space's own.
    Default,
    Pq,
    Hlg,
}

/// How a picture is laid out and coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFormat {
    pub format: PixelFormat,
    pub cs: ColorSpace,
    pub range: Range,
    pub trc: Transfer,
    /// Tone-mapped here: the host gets the RGBA picture, not the planes.
    pub tonemapped: bool,
}

impl FrameFormat {
    /// An SDR picture's format.
    pub fn sdr(format: PixelFormat, cs: ColorSpace, range: Range) -> Self {
        FrameFormat {
            format,
            cs,
            range,
            trc: Transfer::Default,
            tonemapped: false,
        }
    }
}

/// An HDR picture tone-mapped to SDR by a host drawing it from GPU textures, as the
/// library's tone map does it on the CPU (`idn_open_protocol::color`): PQ or HLG (`hlg`)
/// to linear light with `white` nits as 1.0, BT.2020 primaries to BT.709 when `wide`,
/// clipped, sRGB-encoded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneMap {
    pub hlg: bool,
    pub white: f32,
    pub wide: bool,
}

/// The most planes a [`VideoFrame`] has.
pub const MAX_PLANES: usize = 4;

/// One plane of a picture: its bytes and the bytes from one row to the next.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaneRef<'a> {
    pub data: &'a [u8],
    pub stride: u32,
}

/// A picture, borrowed: what the source side hands the host, and what the host hands
/// the output side.
#[derive(Debug, Clone, Copy)]
pub struct VideoFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// Nanoseconds: on the host's clock when the host hands it over; IDN's timestamp
    /// (since the Unix epoch) when the source side does.
    pub timestamp_ns: u64,
    pub format: FrameFormat,
    planes: [PlaneRef<'a>; MAX_PLANES],
    count: usize,
}

impl<'a> VideoFrame<'a> {
    /// A frame of `planes` (the first [`MAX_PLANES`]).
    pub fn new(
        width: u32,
        height: u32,
        timestamp_ns: u64,
        format: FrameFormat,
        planes: &[PlaneRef<'a>],
    ) -> Self {
        let mut p = [PlaneRef::default(); MAX_PLANES];
        let count = planes.len().min(MAX_PLANES);
        p[..count].copy_from_slice(&planes[..count]);
        VideoFrame {
            width,
            height,
            timestamp_ns,
            format,
            planes: p,
            count,
        }
    }

    pub fn planes(&self) -> &[PlaneRef<'a>] {
        &self.planes[..self.count]
    }
}

/// A block of sound, planar float: one `Vec` per channel. What the source side and the
/// routed side hand the host.
#[derive(Debug, Clone, Copy)]
pub struct AudioFrame<'a> {
    pub sample_rate: u32,
    /// Nanoseconds: IDN's timestamp from the source side, the host's clock from the
    /// routed side.
    pub timestamp_ns: u64,
    pub channels: &'a [Vec<f32>],
}

impl AudioFrame<'_> {
    /// The shortest channel's length: what a host reads from every one.
    pub fn frames(&self) -> usize {
        self.channels.iter().map(Vec::len).min().unwrap_or(0)
    }
}

/// An IDN timestamp (100 ns since the Unix epoch) in nanoseconds.
pub fn timestamp_ns(idn: i64) -> u64 {
    (idn.max(0) as u64).saturating_mul(100)
}

/// How picture `pic`, whose source announced `color` (§3.10.4, §7.1.2), goes to a host.
/// PQ/HLG pictures go to the host as HDR (it tone-maps them itself), unless
/// `tone_map_white` gives the SDR white (nits) to tone-map them here with: then the
/// library's tone map (PQ/HLG → linear → SDR white → BT.709 → sRGB) writes plain
/// full-range RGBA into `rgba` (its buffer kept from one picture to the next), so the
/// picture is right whatever the host's own HDR settings say (OBS's conversion left an
/// 80 nit white at Y 177 even at a matching white level).
pub fn frame_for(
    pic: &Picture,
    color: &ColorInfo,
    tone_map_white: Option<u32>,
    rgba: &mut Vec<u8>,
) -> FrameFormat {
    let format = match (pic.fourcc, pic.planes.len()) {
        (Fourcc::Shq0, _) => PixelFormat::I420,
        (Fourcc::Shq2, 3) => PixelFormat::I422,
        (Fourcc::Shq4, 3) => PixelFormat::I444,
        (Fourcc::Shq7, _) | (Fourcc::Shq2, _) => PixelFormat::I42A,
        (_, 4) => PixelFormat::Yuva,
        _ => PixelFormat::I444,
    };
    let (cs, trc) = match color.transfer.as_str() {
        "bt_2100_pq" => (ColorSpace::Bt2100Pq, Transfer::Pq),
        "bt_2100_hlg" => (ColorSpace::Bt2100Hlg, Transfer::Hlg),
        _ => (
            match color.matrix.as_str() {
                "bt_601" => ColorSpace::Bt601,
                _ => ColorSpace::Bt709,
            },
            Transfer::Default,
        ),
    };
    let range = if color.range == "full" {
        Range::Full
    } else {
        Range::Partial
    };
    let hdr = trc != Transfer::Default;
    let Some(white) = tone_map_white.filter(|_| hdr) else {
        return FrameFormat {
            format,
            cs,
            range,
            trc,
            tonemapped: false,
        };
    };
    use idn_open_protocol::color::{AlphaMode, ColorConfig, Matrix, Primaries, Transfer as T};
    let c = ColorConfig {
        matrix: Matrix::from_name(&color.matrix).unwrap_or(Matrix::Bt2020),
        limited: color.range != "full",
        transfer: T::from_name(&color.transfer),
        primaries: Primaries::from_name(&color.primaries),
        sdr_white_nits: white as f32,
        ..Default::default()
    };
    let alpha = if pic.planes.len() == 4 {
        AlphaMode::Straight
    } else {
        AlphaMode::Opaque
    };
    idn_open_protocol::color::planes_to_rgba_into(
        &pic.planes,
        pic.width,
        pic.height,
        alpha,
        &c,
        rgba,
    );
    FrameFormat {
        format: PixelFormat::Rgba,
        cs: ColorSpace::Srgb,
        range: Range::Full,
        trc: Transfer::Default,
        tonemapped: true,
    }
}

/// How a host drawing from GPU textures tone-maps a picture of colour `color` handed over
/// as `ff` (not tone-mapped here): PQ or HLG to SDR white at `white` nits, BT.2020
/// primaries to BT.709, as the library's tone map on the CPU; `None` for SDR (drawn as it
/// is).
pub fn gpu_tone_map(color: &ColorInfo, ff: FrameFormat, white: u32) -> Option<ToneMap> {
    let hlg = match ff.trc {
        Transfer::Pq => false,
        Transfer::Hlg => true,
        Transfer::Default => return None,
    };
    Some(ToneMap {
        hlg,
        white: white as f32,
        wide: matches!(color.primaries.as_str(), "bt_2020" | "bt_2100"),
    })
}

/// The log's description of an HDR frame converted here.
pub(crate) fn tonemap_note(transfer: &str, white: u32) -> String {
    format!(
        "sRGB, tone-mapped here from {} with SDR white {} nits",
        if transfer == "bt_2100_hlg" {
            "BT.2100 HLG"
        } else {
            "BT.2100 PQ"
        },
        white
    )
}

/// Min/max of the Y plane and of the chroma planes: limited-range video stays within
/// 16–235 (Y) and 16–240 (Cb/Cr); full range reaches 0 and 255.
pub(crate) fn levels(pic: &Picture) -> String {
    let span = |d: &[u8]| {
        d.iter()
            .fold((255u8, 0u8), |(lo, hi), &v| (lo.min(v), hi.max(v)))
    };
    let mut out = String::from("levels");
    for (name, p) in ["Y", "Cb", "Cr", "A"].iter().zip(pic.planes.iter()) {
        let (lo, hi) = span(&p.data);
        out.push_str(&format!(" {name} {lo}-{hi}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::shq::{Format, Plane};

    /// A 4×2 picture of `planes` full-size planes (mid grey).
    fn picture(fourcc: Fourcc, planes: usize) -> Picture {
        let (width, height) = (4, 2);
        Picture {
            fourcc,
            width,
            height,
            format: Format::New,
            quality: 90,
            short_dc: false,
            high_precision: false,
            planes: (0..planes)
                .map(|_| Plane {
                    width,
                    height,
                    data: vec![128; width * height],
                })
                .collect(),
            precise: None,
            coefficients: None,
        }
    }

    fn color(transfer: &str, matrix: &str, range: &str) -> ColorInfo {
        ColorInfo {
            transfer: transfer.into(),
            matrix: matrix.into(),
            range: range.into(),
            ..ColorInfo::default()
        }
    }

    /// Each picture layout goes to the host in the plane layout it is in.
    #[test]
    fn plane_layouts_for_the_host() {
        let sdr = ColorInfo::default();
        let mut rgba = Vec::new();
        for (fourcc, planes, want) in [
            (Fourcc::Shq0, 3, PixelFormat::I420),
            (Fourcc::Shq2, 3, PixelFormat::I422),
            (Fourcc::Shq2, 4, PixelFormat::I42A),
            (Fourcc::Shq7, 4, PixelFormat::I42A),
            (Fourcc::Shq4, 3, PixelFormat::I444),
            (Fourcc::Shq9, 4, PixelFormat::Yuva),
            (Fourcc::Shq9, 3, PixelFormat::I444),
        ] {
            let ff = frame_for(&picture(fourcc, planes), &sdr, Some(203), &mut rgba);
            assert_eq!(ff.format, want, "{fourcc:?} with {planes} planes");
            assert!(!ff.tonemapped);
        }
        assert!(rgba.is_empty(), "an SDR picture isn't tone-mapped");
    }

    /// SDR: the colour space from the matrix, the range as announced, the default
    /// transfer. HDR: as HDR for the host's own tone map, or tone-mapped here to
    /// full-range sRGB RGBA when the source's setting says so.
    #[test]
    fn colour_space_range_and_tone_map() {
        let pic = picture(Fourcc::Shq4, 3);
        let mut rgba = Vec::new();
        let ff = frame_for(&pic, &ColorInfo::default(), None, &mut rgba);
        assert_eq!(
            (ff.cs, ff.range, ff.trc),
            (ColorSpace::Bt709, Range::Partial, Transfer::Default)
        );
        let ff = frame_for(&pic, &color("bt_601", "bt_601", "full"), None, &mut rgba);
        assert_eq!((ff.cs, ff.range), (ColorSpace::Bt601, Range::Full));
        // HDR handed to the host as HDR.
        let pq = color("bt_2100_pq", "bt_2020", "limited");
        let ff = frame_for(&pic, &pq, None, &mut rgba);
        assert_eq!(
            ff,
            FrameFormat {
                format: PixelFormat::I444,
                cs: ColorSpace::Bt2100Pq,
                range: Range::Partial,
                trc: Transfer::Pq,
                tonemapped: false,
            }
        );
        assert!(rgba.is_empty());
        let hlg = color("bt_2100_hlg", "bt_2020", "limited");
        let ff = frame_for(&pic, &hlg, None, &mut rgba);
        assert_eq!((ff.cs, ff.trc), (ColorSpace::Bt2100Hlg, Transfer::Hlg));
        // HDR tone-mapped here.
        for hdr in [&pq, &hlg] {
            let ff = frame_for(&pic, hdr, Some(203), &mut rgba);
            assert_eq!(
                ff,
                FrameFormat {
                    format: PixelFormat::Rgba,
                    cs: ColorSpace::Srgb,
                    range: Range::Full,
                    trc: Transfer::Default,
                    tonemapped: true,
                }
            );
            assert_eq!(rgba.len(), pic.width * pic.height * 4);
        }
    }

    /// A host drawing from GPU textures: an HDR picture goes to it as the picture's own
    /// colour space and range (nothing tone-mapped on the CPU), with the tone map for its
    /// transfer and primaries; SDR is drawn as it is.
    #[test]
    fn a_gpu_host_tone_maps_in_its_effect() {
        let pic = picture(Fourcc::Shq4, 3);
        let mut rgba = Vec::new();
        let pq = ColorInfo {
            primaries: "bt_2020".into(),
            ..color("bt_2100_pq", "bt_2020", "limited")
        };
        let ff = frame_for(&pic, &pq, None, &mut rgba);
        assert!(!ff.tonemapped && rgba.is_empty());
        assert_eq!(
            gpu_tone_map(&pq, ff, 203),
            Some(ToneMap {
                hlg: false,
                white: 203.0,
                wide: true,
            })
        );
        let hlg = color("bt_2100_hlg", "bt_2020", "limited");
        let ff = frame_for(&pic, &hlg, None, &mut rgba);
        let t = gpu_tone_map(&hlg, ff, 100).unwrap();
        assert!(t.hlg && t.white == 100.0);
        let sdr = ColorInfo::default();
        let ff = frame_for(&pic, &sdr, None, &mut rgba);
        assert_eq!(gpu_tone_map(&sdr, ff, 203), None);
    }

    #[test]
    fn a_frame_keeps_its_planes_and_timestamps_are_nanoseconds() {
        let y = [1u8; 8];
        let f = VideoFrame::new(
            4,
            2,
            5,
            FrameFormat::sdr(PixelFormat::I422, ColorSpace::Bt709, Range::Partial),
            &[PlaneRef {
                data: &y,
                stride: 4,
            }],
        );
        assert_eq!(f.planes().len(), 1);
        assert_eq!(f.planes()[0].data.len(), 8);
        assert_eq!(timestamp_ns(-3), 0);
        assert_eq!(timestamp_ns(7), 700);
        let ch = [vec![0.0f32; 4], vec![0.0; 3]];
        let a = AudioFrame {
            sample_rate: 48_000,
            timestamp_ns: 0,
            channels: &ch,
        };
        assert_eq!(a.frames(), 3);
    }
}
