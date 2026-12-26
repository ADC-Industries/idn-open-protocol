//! Pictures on the application's GPU put into an encoder's input without the CPU's
//! memory (§E.27): VA-API's surfaces and Vulkan Video's images (Linux), NVENC's CUDA
//! frames (Linux), Direct3D 12's textures (Windows); the writer chosen by the encoder's
//! frames.

use crate::ffi;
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
/// scaler): `at`, one byte of a plane in the picture's buffer (`src`, which each shader
/// declares: a storage array of words), `off` its offset and `row` its row bytes;
/// `sample`, a plane of `w` × `h` sampled at (`fx`, `fy`), one sample covering `sx` × `sy` of
/// its own, 0–255: bilinear, averaged below half size (fine detail shimmered in a small
/// stream of a large picture) with the CPU's taps
/// ([`TAPS_WGSL`](idn_open_protocol::scale::TAPS_WGSL)); `byte`, that rounded into a byte.
/// Each shader's parameter block starts with [`sample_params`]'s
/// words: `yoff, yrow, sw, sh, cboff, croff, crow, scw, sch, dw, dh`.
pub(super) const SAMPLE_WGSL: &str = r#"
fn at(off: u32, row: u32, x: u32, y: u32) -> f32 {
    let i = off + y * row + x;
    return f32((src[i >> 2u] >> ((i & 3u) * 8u)) & 255u);
}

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

fn byte(v: f32) -> u32 { return u32(round(clamp(v, 0.0, 255.0))); }
"#;

/// A writer's shader: its own parameter block, bindings and entry points, with
/// [`SAMPLE_WGSL`] and the taps it takes.
pub(super) fn shader(own: &str) -> String {
    let taps = idn_open_protocol::scale::TAPS_WGSL;
    format!("{own}\n{taps}\n{SAMPLE_WGSL}")
}

/// The first words of every writer's parameter block for `pic` drawn at `dw` × `dh`: Y's
/// offset, row bytes, width and height; Cb's and Cr's offsets, their row bytes, width and
/// height; the size drawn.
pub(super) fn sample_params(
    pic: &idn_open_protocol::gpu::GpuPicture,
    (dw, dh): (u32, u32),
) -> io::Result<[u32; 11]> {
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
    // encoder's device to be made whole.)
    drop(nv12::Nv12Draw::new(hand));
    #[cfg(target_os = "linux")]
    if let Err(e) = vaapi::VaWriter::new(hand) {
        return vec![format!("pictures drawn into VA-API's encoder: {e}")];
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
    /// The writer for the encoder's frames like `hw`.
    pub(crate) fn new(
        hand: &idn_open_protocol::gpu::GpuHandIn,
        #[cfg_attr(windows, allow(unused_variables))] hw: &ffi::Frame,
    ) -> io::Result<GpuWriter> {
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
                return cuda::CudaWriter::new(hand).map(GpuWriter::Cuda);
            }
            if kind == Some(T::AV_HWDEVICE_TYPE_VULKAN) {
                return vulkan::VkWriter::new(hand).map(GpuWriter::Vk);
            }
            vaapi::VaWriter::new(hand).map(GpuWriter::Va)
        }
        #[cfg(windows)]
        return d3d12::D3d12Writer::new(hand).map(GpuWriter::D3d12);
    }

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
