//! Pictures the GPU decoded (VA-API) kept on the GPU (spec/extensions/idn-extensions.md
//! §E.27, R.28): each picture's surface mapped as DMA-BUF (a layer per plane: Y as R8,
//! Cb and Cr as GR88; R16 and GR32 above 8 bits), its planes imported into the
//! application's Vulkan device as textures (once per surface of the decoder's pool), and
//! converted there into planar Y'CbCr, 4:2:0 or 4:2:2 as decoded, in a buffer laid out as
//! `gpu/1`'s slots are. Nothing goes through the CPU's memory; on an integrated GPU the
//! download it replaces read 12 MB and wrote 16 MB a 2160p picture.
//!
//! 8-bit pictures: 4:2:0 (NV12, or three planes) and 4:2:2 (NV16, three planes, or packed
//! YUYV, as Intel's decoders give HEVC 4:2:2). 10-bit ones: 4:2:0 (P010), handed over in 16
//! bits a sample, or rounded to 8 there where that wasn't asked for. Others, or a driver that
//! can't import the planes, are downloaded as before.

use crate::dmabuf::{Shape, import};
use crate::ffi;
use crate::gpu_convert::{Converter, DeepConverter, err};
use crate::surfaces::Surfaces;
use ffmpeg_sys_next as ff;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::picture::Depth;
use std::io;

/// A surface's planes as textures (up to three; the first again where there are fewer),
/// their shape, and what a sample is kept in.
type Imported = ([wgpu::Texture; 3], Shape, Depth);

pub struct VaToGpu {
    // (First: let go before the rest.)
    /// Each surface's planes, by surface and size.
    surfaces: Surfaces<(usize, u32, u32), Imported>,
    hand: GpuHandIn,
    conv: Converter,
    /// For surfaces of 16-bit samples, once one came.
    deep: Option<DeepConverter>,
}

// SAFETY: wgpu's types are Send and Sync (checked in idn_open_protocol::gpu); the surfaces'
// keys are plain numbers; their pool's reference is FFmpeg's refcounted buffer (`BufferRef`,
// Send), used only by the importer's owner.
unsafe impl Send for VaToGpu {}

impl VaToGpu {
    /// On `hand`'s device, which must import DMA-BUF.
    pub fn new(hand: &GpuHandIn) -> io::Result<VaToGpu> {
        if !idn_open_protocol::gpu::imports_dmabuf(&hand.device) {
            return Err(err("this device doesn't import DMA-BUF"));
        }
        let conv = Converter::new(hand);
        Ok(VaToGpu {
            surfaces: Surfaces::new(),
            hand: hand.clone(),
            conv,
            deep: None,
        })
    }

    /// The decoded picture `fr` (a VA-API surface) as planar 4:2:0 or 4:2:2 on the GPU, the
    /// GPU done with it: an 8-bit one in 8 bits, one above in samples of `most` (rounded for
    /// [`Depth::Eight`]).
    pub fn picture_at(&mut self, fr: &ffi::Frame, most: Depth) -> io::Result<GpuPicture> {
        // SAFETY: FFmpeg calls on a live frame; the mapped frame is unmapped when dropped,
        // after the GPU's work on it is waited for.
        unsafe {
            let f = fr.0;
            if (*f).format != ff::AVPixelFormat::AV_PIX_FMT_VAAPI as i32 {
                return Err(err("not a VA-API picture"));
            }
            let (w, h) = ((*f).width as u32, (*f).height as u32);
            // 4:2:2 (chroma every row) or 4:2:0, and the samples, by the decoder's pictures'
            // own format.
            let frames = (*f).hw_frames_ctx;
            if frames.is_null() {
                return Err(err("a GPU picture without its frames"));
            }
            self.surfaces.of_pool(frames);
            let sw = (*((*frames).data as *const ff::AVHWFramesContext)).sw_format;
            use ff::AVPixelFormat::*;
            let (full, samples) = match sw {
                AV_PIX_FMT_NV12 | AV_PIX_FMT_YUV420P => (false, Depth::Eight),
                AV_PIX_FMT_NV16 | AV_PIX_FMT_YUYV422 | AV_PIX_FMT_YUV422P => (true, Depth::Eight),
                AV_PIX_FMT_P010LE => (false, Depth::Sixteen),
                other => return Err(err(format!("decoded as {other:?} (not taken there)"))),
            };
            let (cw, ch) = (w.div_ceil(2), if full { h } else { h.div_ceil(2) });
            let surface = (*f).data[3] as usize;
            // Mapped each time: the mapping waits for the decode to finish.
            let m = ffi::Frame::new()?;
            (*m.0).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            if ff::av_hwframe_map(m.0, f, ff::AV_HWFRAME_MAP_READ as i32) < 0 {
                return Err(err("mapping a surface as DMA-BUF"));
            }
            let key = (surface, w, h);
            let hand = &self.hand;
            let (t, shape, depth) = self.surfaces.get(key, || {
                let d = &*((*m.0).data[0] as *const ff::AVDRMFrameDescriptor);
                let (planes, shape, depth) = crate::dmabuf::planes(d)?;
                if depth != samples {
                    return Err(err("a surface whose planes aren't its format's"));
                }
                // Plane `k` as a `format` texture of `size`.
                let plane = |k: usize, format, size| import(hand, &planes[k], format, size, false);
                use wgpu::TextureFormat::{R8Unorm, R16Uint, Rg8Unorm, Rg16Uint, Rgba8Unorm};
                let t = match shape {
                    Shape::SemiPlanar => {
                        let (one, two) = match depth {
                            Depth::Eight => (R8Unorm, Rg8Unorm),
                            Depth::Sixteen => (R16Uint, Rg16Uint),
                        };
                        let y = plane(0, one, (w, h))?;
                        let c = plane(1, two, (cw, ch))?;
                        [y.clone(), c, y]
                    }
                    Shape::Planar => [
                        plane(0, R8Unorm, (w, h))?,
                        plane(1, R8Unorm, (cw, ch))?,
                        plane(2, R8Unorm, (cw, ch))?,
                    ],
                    Shape::Packed => {
                        let t = plane(0, Rgba8Unorm, (cw, h))?;
                        [t.clone(), t.clone(), t]
                    }
                };
                Ok((t, shape, depth))
            })?;
            let mode = match shape {
                Shape::SemiPlanar => 0,
                Shape::Planar => 1,
                Shape::Packed => 2,
            };
            let views: Vec<wgpu::TextureView> = t
                .iter()
                .map(|t| t.create_view(&Default::default()))
                .collect();
            let pic = match depth {
                Depth::Eight => {
                    self.conv
                        .convert([&views[0], &views[1], &views[2]], mode, (w, h), (cw, ch))?
                }
                // (Always Y, then Cb and Cr interleaved: `dmabuf::planes`.)
                Depth::Sixteen => self
                    .deep
                    .get_or_insert_with(|| DeepConverter::new(hand))
                    .convert(&views[0], &views[1], (w, h), most)?,
            };
            drop(m);
            Ok(pic)
        }
    }
}
