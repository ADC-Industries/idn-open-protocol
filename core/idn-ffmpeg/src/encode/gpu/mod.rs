//! Pictures on the application's GPU put into an encoder's input without the CPU's
//! memory (§E.27): VA-API's surfaces and Vulkan Video's images (Linux), NVENC's CUDA
//! frames (Linux), Direct3D 12's textures (Windows); the writer chosen by the encoder's
//! frames.
//!
//! An encoder of 8 bits has NV12 frames and takes 8-bit pictures. One of 10 bits has P010
//! frames (not on Windows: its pictures go through memory) and takes pictures of either
//! depth. Which it is, the frames themselves say ([`surface_depth`]).

use crate::ffi;
use idn_open_protocol::picture::Depth;
use std::io;

#[cfg(target_os = "linux")]
mod cuda;
#[cfg(windows)]
mod d3d12;
#[cfg(any(target_os = "linux", windows))]
mod nv12;
#[cfg(target_os = "linux")]
mod vaapi;
#[cfg(target_os = "linux")]
mod vulkan;

/// The sampling every writer's shader shares (nv12.rs's is tested against the CPU's
/// scaler): `sample`, a plane of `w` × `h` sampled at (`fx`, `fy`), one sample covering
/// `sx` × `sy` of its own: bilinear, averaged below half size (fine detail shimmered in a
/// small stream of a large picture) with the CPU's taps
/// ([`TAPS_WGSL`](idn_open_protocol::scale::TAPS_WGSL)). It reads by `at`, one sample of a
/// plane in the picture's buffer (`src`, which each shader declares: a storage array of
/// words), `off` its offset and `row` its row bytes: [`BYTES_WGSL`]'s or [`WORDS_WGSL`]'s.
/// Each shader's parameter block starts with [`sample_params`]'s
/// words: `yoff, yrow, sw, sh, cboff, croff, crow, scw, sch, dw, dh`.
const SAMPLE_WGSL: &str = r#"
// The mean of the sx × sy samples covered at (fx, fy) in a plane of w × h.
fn mean(off: u32, row: u32, w: u32, h: u32, fx: f32, fy: f32, sx: f32, sy: f32) -> f32 {
    let tx = taps(fx, sx, w);
    let ty = taps(fy, sy, h);
    var sum = 0.0;
    var total = 0.0;
    for (var j = 0u; j < ty.count; j++) {
        let y = tap_index(ty, j);
        var across = 0.0;
        var weights = 0.0;
        for (var i = 0u; i < tx.count; i++) {
            let k = tap_weight(tx, i);
            across += at(off, row, tap_index(tx, i), y) * k;
            weights += k;
        }
        let k = tap_weight(ty, j);
        sum += across * k;
        total += weights * k;
    }
    return sum / total;
}

// At (fx, fy) in a plane of w × h: bilinear, averaged below half size.
fn sample(off: u32, row: u32, w: u32, h: u32, fx: f32, fy: f32, sx: f32, sy: f32) -> f32 {
    if averaged(sx) || averaged(sy) {
        return mean(off, row, w, h, fx, fy, sx, sy);
    }
    let x = clamp(fx, 0.0, f32(w - 1u));
    let y = clamp(fy, 0.0, f32(h - 1u));
    let x0 = u32(floor(x));
    let y0 = u32(floor(y));
    let x1 = min(x0 + 1u, w - 1u);
    let y1 = min(y0 + 1u, h - 1u);
    let ax = x - f32(x0);
    let ay = y - f32(y0);
    let top = mix(at(off, row, x0, y0), at(off, row, x1, y0), ax);
    let bot = mix(at(off, row, x0, y1), at(off, row, x1, y1), ax);
    return mix(top, bot, ay);
}
"#;

/// For surfaces of 8 bits: `at`, a byte of an 8-bit picture, 0–255; `byte`, a sample
/// rounded into one.
const BYTES_WGSL: &str = r#"
fn at(off: u32, row: u32, x: u32, y: u32) -> f32 {
    let i = off + y * row + x;
    return f32((src[i >> 2u] >> ((i & 3u) * 8u)) & 255u);
}

fn byte(v: f32) -> u32 { return u32(round(clamp(v, 0.0, 255.0))); }
"#;

/// For surfaces of 10 bits (P010: the value in the upper bits of 16): `luma` and `chroma`,
/// the surface's samples at (x, y) from a picture of 16 bits a sample (the parameter block's
/// `wide` 1) or of 8 (`wide` 0: `v << 8`). Where nothing is scaled they are the CPU's to the
/// bit (`p216_to_p010`: luma as it is, 4:2:2's chroma rows averaged in pairs, rounded up), by
/// whole numbers: a surface's low six bits aren't looked at, so a 10-bit value a hair too
/// low would be the next one down. Scaled, a place is found as NV12's shader finds it, divided
/// last: the ratio rounded first puts the places of a wide picture further off.
const WORDS_WGSL: &str = r#"
fn wide_at(off: u32, row: u32, x: u32, y: u32) -> u32 {
    let i = off + y * row + (x << p.wide);
    let v = src[i >> 2u] >> ((i & 3u) * 8u);
    return select((v & 255u) << 8u, v & 65535u, p.wide == 1u);
}

fn at(off: u32, row: u32, x: u32, y: u32) -> f32 { return f32(wide_at(off, row, x, y)); }

fn rounded(v: f32) -> u32 { return u32(floor(clamp(v, 0.0, 65535.0) + 0.5)); }

fn luma(x: u32, y: u32) -> u32 {
    if (p.sw == p.dw && p.sh == p.dh) { return wide_at(p.yoff, p.yrow, x, y); }
    let sx = f32(p.sw) / f32(p.dw);
    let sy = f32(p.sh) / f32(p.dh);
    let fx = (f32(x) + 0.5) * f32(p.sw) / f32(p.dw) - 0.5;
    let fy = (f32(y) + 0.5) * f32(p.sh) / f32(p.dh) - 0.5;
    return rounded(sample(p.yoff, p.yrow, p.sw, p.sh, fx, fy, sx, sy));
}

// Of the plane at `off`: Cb's or Cr's.
fn chroma(off: u32, x: u32, y: u32) -> u32 {
    let cw = (p.dw + 1u) / 2u;
    let ch = (p.dh + 1u) / 2u;
    if (p.scw == cw && p.sch == ch) { return wide_at(off, p.crow, x, y); }
    if (p.scw == cw && p.sch == p.dh) {
        let a = wide_at(off, p.crow, x, min(2u * y, p.sch - 1u));
        let b = wide_at(off, p.crow, x, min(2u * y + 1u, p.sch - 1u));
        return (a + b + 1u) / 2u;
    }
    let sx = f32(p.scw) / f32(cw);
    let sy = f32(p.sch) / f32(ch);
    let fx = (f32(x) + 0.5) * f32(p.scw) / f32(cw) - 0.5;
    let fy = (f32(y) + 0.5) * f32(p.sch) / f32(ch) - 0.5;
    return rounded(sample(off, p.crow, p.scw, p.sch, fx, fy, sx, sy));
}
"#;

/// A writer's shader for surfaces of `surface` bits: its own parameter block (`p`; with
/// `wide` for [`Depth::Sixteen`]), bindings and entry points, with [`SAMPLE_WGSL`], the taps
/// it takes and the samples of that depth.
pub(super) fn shader(own: &str, surface: Depth) -> String {
    let taps = idn_open_protocol::scale::TAPS_WGSL;
    let samples = match surface {
        Depth::Eight => BYTES_WGSL,
        Depth::Sixteen => WORDS_WGSL,
    };
    format!("{own}\n{taps}\n{samples}\n{SAMPLE_WGSL}")
}

/// What the samples of an encoder's input surface `hw` are kept in: bytes (NV12), or 16
/// bits with 10 that count (P010).
pub(super) fn surface_depth(hw: &ffi::Frame) -> io::Result<Depth> {
    use ffmpeg_sys_next::{AVHWFramesContext, AVPixelFormat as F};
    // SAFETY: reading the frame's frames context (FFmpeg's, held by the frame), checked.
    let format = unsafe {
        let frames = (*hw.0).hw_frames_ctx;
        if frames.is_null() {
            return Err(crate::gpu_convert::err("a surface without its frames"));
        }
        (*((*frames).data as *const AVHWFramesContext)).sw_format
    };
    match format {
        F::AV_PIX_FMT_NV12 => Ok(Depth::Eight),
        F::AV_PIX_FMT_P010LE => Ok(Depth::Sixteen),
        f => Err(crate::gpu_convert::err(format!(
            "an encoder surface of {f:?}"
        ))),
    }
}

/// The parameter block's `wide` for `pic` (a shader for surfaces of 8 bits reads none).
pub(super) fn wide(pic: &idn_open_protocol::gpu::GpuPicture) -> u32 {
    u32::from(pic.desc.depth == Depth::Sixteen)
}

/// The first words of every writer's parameter block for `pic` drawn at `dw` × `dh` into a
/// surface of `surface` bits: Y's offset, row bytes, width and height; Cb's and Cr's
/// offsets, their row bytes, width and height; the size drawn. `Unsupported` for a 16-bit
/// picture into a surface of 8.
pub(super) fn sample_params(
    pic: &idn_open_protocol::gpu::GpuPicture,
    (dw, dh): (u32, u32),
    surface: Depth,
) -> io::Result<[u32; 11]> {
    if surface == Depth::Eight {
        pic.needs_eight("drawing into an encoder")?;
    }
    let [y, cb, cr] = &pic.planes[..] else {
        return Err(crate::gpu_convert::err("a picture without three planes"));
    };
    Ok([
        y.offset as u32,
        y.row_bytes,
        y.width,
        y.height,
        cb.offset as u32,
        cr.offset as u32,
        cb.row_bytes,
        cb.width,
        cb.height,
        dw,
        dh,
    ])
}

/// `words` as the bytes of a uniform buffer.
pub(super) fn param_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Waits (2 s at most) for the GPU to finish `sub`.
pub(super) fn wait(
    hand: &idn_open_protocol::gpu::GpuHandIn,
    sub: Option<wgpu::SubmissionIndex>,
) -> io::Result<()> {
    hand.device
        .poll(wgpu::PollType::Wait {
            submission_index: sub,
            timeout: Some(std::time::Duration::from_secs(2)),
        })
        .map_err(crate::gpu_convert::err)?;
    Ok(())
}

/// The writers' shaders made once on `hand`'s device and let go
/// ([`prepare_gpu`](crate::prepare_gpu)); what the device can't do, with why.
pub(crate) fn prepare(hand: &idn_open_protocol::gpu::GpuHandIn) -> Vec<String> {
    // (The one shader of the CUDA, Vulkan Video and Direct3D 12 writers, which need an
    // encoder's device to be made whole; the 10-bit one where there are 10-bit surfaces.)
    drop(nv12::Nv12Draw::new(hand, Depth::Eight));
    #[cfg(target_os = "linux")]
    {
        drop(nv12::Nv12Draw::new(hand, Depth::Sixteen));
        for surface in [Depth::Eight, Depth::Sixteen] {
            if let Err(e) = vaapi::VaWriter::new(hand, surface) {
                return vec![format!("pictures drawn into VA-API's encoder: {e}")];
            }
        }
    }
    Vec::new()
}

/// Pictures on the application's GPU put into an encoder's input there: VA-API's
/// surfaces drawn into (Linux), Direct3D 12's textures copied into (Windows).
// One per encoder: its size doesn't matter.
#[allow(clippy::large_enum_variant)]
pub(crate) enum GpuWriter {
    /// VA-API surfaces and Vulkan Video's images (both mapped as DMA-BUF).
    #[cfg(target_os = "linux")]
    Va(vaapi::VaWriter),
    /// NVENC's CUDA frames (through CUDA's external memory).
    #[cfg(target_os = "linux")]
    Cuda(cuda::CudaWriter),
    /// Vulkan Video's frames (through FFmpeg's own Vulkan device).
    #[cfg(target_os = "linux")]
    Vk(vulkan::VkWriter),
    #[cfg(windows)]
    D3d12(d3d12::D3d12Writer),
}

impl GpuWriter {
    /// The writer for the encoder's frames like `hw`, of their depth.
    pub(crate) fn new(
        hand: &idn_open_protocol::gpu::GpuHandIn,
        hw: &ffi::Frame,
    ) -> io::Result<GpuWriter> {
        let surface = surface_depth(hw)?;
        #[cfg(target_os = "linux")]
        {
            use ffmpeg_sys_next::AVHWDeviceType as T;
            // SAFETY: reading the frame's frames context (FFmpeg's, held by the frame).
            let kind = unsafe {
                let frames = (*hw.0).hw_frames_ctx;
                (!frames.is_null()).then(|| {
                    (*(*((*frames).data as *const ffmpeg_sys_next::AVHWFramesContext)).device_ctx)
                        .type_
                })
            };
            if kind == Some(T::AV_HWDEVICE_TYPE_CUDA) {
                return cuda::CudaWriter::new(hand, surface).map(GpuWriter::Cuda);
            }
            if kind == Some(T::AV_HWDEVICE_TYPE_VULKAN) {
                return vulkan::VkWriter::new(hand, surface).map(GpuWriter::Vk);
            }
            vaapi::VaWriter::new(hand, surface).map(GpuWriter::Va)
        }
        #[cfg(windows)]
        {
            if surface != Depth::Eight {
                return Err(crate::gpu_convert::err(
                    "Direct3D 12's encoder takes 10-bit pictures from memory only",
                ));
            }
            d3d12::D3d12Writer::new(hand).map(GpuWriter::D3d12)
        }
    }

    /// `pic` drawn into the encoder's surface `hw`, of the pool [`new`](Self::new)'s was
    /// from, scaled to its `size`; the GPU done with it on return. `Unsupported` for a
    /// 16-bit picture into a surface of 8 bits, and where the driver takes no 16-bit
    /// planes to draw into.
    pub(crate) fn write(
        &mut self,
        hw: &ffi::Frame,
        pic: &idn_open_protocol::gpu::GpuPicture,
        size: (usize, usize),
    ) -> io::Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            GpuWriter::Va(w) => w.write(hw, pic, size),
            #[cfg(target_os = "linux")]
            GpuWriter::Cuda(w) => w.write(hw, pic, size),
            #[cfg(target_os = "linux")]
            GpuWriter::Vk(w) => w.write(hw, pic, size),
            #[cfg(windows)]
            GpuWriter::D3d12(w) => w.write(hw, pic, size),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
