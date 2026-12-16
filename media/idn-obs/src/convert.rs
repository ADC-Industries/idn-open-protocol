//! The kit's picture formats as OBS's, and OBS's colour matrix for them.

use crate::ffi;
use idn_plugin_kit::{ColorSpace, FrameFormat, PixelFormat, Range, Transfer};

pub(crate) fn format(f: PixelFormat) -> ffi::video_format {
    match f {
        PixelFormat::I420 => ffi::video_format_VIDEO_FORMAT_I420,
        PixelFormat::I422 => ffi::video_format_VIDEO_FORMAT_I422,
        PixelFormat::I444 => ffi::video_format_VIDEO_FORMAT_I444,
        PixelFormat::I42A => ffi::video_format_VIDEO_FORMAT_I42A,
        PixelFormat::Yuva => ffi::video_format_VIDEO_FORMAT_YUVA,
        PixelFormat::Rgba => ffi::video_format_VIDEO_FORMAT_RGBA,
    }
}

pub(crate) fn colorspace(cs: ColorSpace) -> ffi::video_colorspace {
    match cs {
        ColorSpace::Bt601 => ffi::video_colorspace_VIDEO_CS_601,
        ColorSpace::Bt709 => ffi::video_colorspace_VIDEO_CS_709,
        ColorSpace::Bt2100Pq => ffi::video_colorspace_VIDEO_CS_2100_PQ,
        ColorSpace::Bt2100Hlg => ffi::video_colorspace_VIDEO_CS_2100_HLG,
        ColorSpace::Srgb => ffi::video_colorspace_VIDEO_CS_SRGB,
    }
}

pub(crate) fn range(r: Range) -> ffi::video_range_type {
    match r {
        Range::Partial => ffi::video_range_type_VIDEO_RANGE_PARTIAL,
        Range::Full => ffi::video_range_type_VIDEO_RANGE_FULL,
    }
}

pub(crate) fn trc(t: Transfer) -> ffi::video_trc {
    match t {
        Transfer::Default => ffi::video_trc_VIDEO_TRC_DEFAULT,
        Transfer::Pq => ffi::video_trc_VIDEO_TRC_PQ,
        Transfer::Hlg => ffi::video_trc_VIDEO_TRC_HLG,
    }
}

/// OBS's colour matrix and ranges for the colour space and range last handed over,
/// asked of OBS again when they change.
pub(crate) struct ColorParams {
    last: Option<(ColorSpace, Range)>,
    pub matrix: [f32; 16],
    pub range_min: [f32; 3],
    pub range_max: [f32; 3],
}

impl ColorParams {
    pub(crate) fn new() -> Self {
        ColorParams {
            last: None,
            matrix: [0f32; 16],
            range_min: [0f32; 3],
            range_max: [0f32; 3],
        }
    }

    /// Up to date for `ff`.
    pub(crate) fn update(&mut self, ff: &FrameFormat) {
        if self.last == Some((ff.cs, ff.range)) {
            return;
        }
        // SAFETY: room for the 16 floats and the two sets of 3 it writes.
        unsafe {
            ffi::video_format_get_parameters(
                colorspace(ff.cs),
                range(ff.range),
                self.matrix.as_mut_ptr(),
                self.range_min.as_mut_ptr(),
                self.range_max.as_mut_ptr(),
            );
        }
        self.last = Some((ff.cs, ff.range));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of the kit's formats has OBS's own.
    #[test]
    fn formats_map_to_obs() {
        assert_eq!(
            format(PixelFormat::I42A),
            ffi::video_format_VIDEO_FORMAT_I42A
        );
        assert_eq!(
            colorspace(ColorSpace::Bt2100Hlg),
            ffi::video_colorspace_VIDEO_CS_2100_HLG
        );
        assert_eq!(range(Range::Full), ffi::video_range_type_VIDEO_RANGE_FULL);
        assert_eq!(trc(Transfer::Pq), ffi::video_trc_VIDEO_TRC_PQ);
    }
}
