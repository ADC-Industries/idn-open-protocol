//! Pictures drawn for encoders of 10 bits: P010 in a buffer against the CPU's
//! (`p216_to_p010`, what a picture that goes through memory gets), and both depths into the
//! surfaces of each encoder device this machine has, read back from there. No encoder is
//! opened.

use super::nv12::{Nv12Draw, nv12_at, nv12_pitch, nv12_size};
use super::{GpuWriter, surface_depth};
use crate::encode::{p216_to_p010, to_nv12};
use crate::ffi::{self, BufferRef, Frame};
use ff::AVPixelFormat as F;
use ffmpeg_sys_next as ff;
use idn_open_protocol::gpu::{
    AdapterOpts, GpuHandIn, GpuPicture, PlaneAt, ReadBuffers, adapter, open_device, open_on,
    slot_layout,
};
use idn_open_protocol::picture::{Depth, PictureDesc};
use idn_open_protocol::shq::{Fourcc, Plane, Plane16};
use std::io;
use std::sync::Arc;

type Size = (usize, usize);

/// A picture of noise, `w` × `h` with chroma 4:2:2 or 4:2:0, only the bits of `keep` in its
/// samples.
fn noise((w, h): Size, four22: bool, keep: u16) -> Vec<Plane16> {
    let mut seed = 5u32;
    let c = (w.div_ceil(2), if four22 { h } else { h.div_ceil(2) });
    [(w, h), c, c]
        .into_iter()
        .map(|(width, height)| Plane16 {
            width,
            height,
            data: (0..width * height)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (seed >> 15) as u16 & keep
                })
                .collect(),
        })
        .collect()
}

/// `planes` on the GPU in samples of `depth` (the upper byte alone for 8 bits).
fn on_gpu(hand: &GpuHandIn, planes: &[Plane16], depth: Depth) -> GpuPicture {
    let sizes: Vec<(u32, u32)> = planes
        .iter()
        .map(|p| (p.width as u32, p.height as u32))
        .collect();
    let (at, bytes) = slot_layout(&sizes, depth);
    let mut data = vec![0u8; bytes as usize];
    for (p, at) in planes.iter().zip(&at) {
        for (y, row) in p.data.chunks_exact(p.width).enumerate() {
            let start = at.offset as usize + y * at.row_bytes as usize;
            for (x, v) in row.iter().enumerate() {
                match depth {
                    Depth::Eight => data[start + x] = (v >> 8) as u8,
                    Depth::Sixteen => {
                        data[start + 2 * x..start + 2 * x + 2].copy_from_slice(&v.to_le_bytes())
                    }
                }
            }
        }
    }
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    hand.queue.write_buffer(&buffer, 0, &data);
    let mut desc = PictureDesc::of_planes(&sizes);
    if depth == Depth::Sixteen {
        (desc.depth, desc.bits) = (depth, 16);
    }
    GpuPicture::new(Arc::new(buffer), at, desc)
}

/// `pic` drawn by `draw` (for surfaces of `surface`) at `w` × `h` and read back: Y, then
/// CbCr pairs, a byte `v` as `v << 8`.
fn drawn(
    hand: &GpuHandIn,
    draw: &Nv12Draw,
    surface: Depth,
    pic: &GpuPicture,
    (w, h): Size,
) -> Vec<Vec<u16>> {
    let (dw, dh) = (w as u32, h as u32);
    let pitch = nv12_pitch(dw, surface);
    let at = nv12_at(dh, pitch);
    let out = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: nv12_size(dh, pitch),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    draw.draw(pic, &out, (dw, dh), at).unwrap();
    let plane = |offset, width, height| PlaneAt {
        offset,
        row_bytes: pitch,
        width,
        height,
    };
    let planes = vec![
        plane(0, dw, dh),
        plane(u64::from(at.uvoff), 2 * dw.div_ceil(2), dh.div_ceil(2)),
    ];
    let desc = PictureDesc {
        depth: surface,
        ..PictureDesc::eight(Fourcc::Shq0, dw, dh)
    };
    GpuPicture::new(Arc::new(out), planes, desc)
        .read_planes16_kept(hand, &ReadBuffers::default())
        .unwrap()
}

/// The planes of a P010 frame: Y, then CbCr pairs.
fn p010_planes(f: &Frame, (w, h): Size) -> Vec<Vec<u16>> {
    vec![
        f.to_plane16(0, w, h).data,
        f.to_plane16(1, 2 * w.div_ceil(2), h.div_ceil(2)).data,
    ]
}

/// The planes of an NV12 frame: Y, then CbCr pairs.
fn nv12_planes(f: &Frame, (w, h): Size) -> Vec<Vec<u8>> {
    vec![
        f.to_plane(0, w, h).data,
        f.to_plane(1, 2 * w.div_ceil(2), h.div_ceil(2)).data,
    ]
}

/// The CPU's P010 of a picture that fits as it is.
fn p010_of(planes: &[Plane16], size: Size) -> Vec<Vec<u16>> {
    let f = Frame::p010(size.0, size.1).unwrap();
    p216_to_p010(planes, planes[1].height, &f, size);
    p010_planes(&f, size)
}

/// Where nothing is scaled, the picture a 10-bit encoder gets from the GPU is the one it gets
/// through memory, to the bit: 16-bit samples and bytes, 4:2:2 and 4:2:0, odd sizes too.
#[test]
fn p010_drawn_on_the_gpu_is_the_cpus() {
    let Some(hand) = open_device("p010 test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let draw = Nv12Draw::new(&hand, Depth::Sixteen);
    for size in [(1920, 1080), (64, 36), (37, 9), (127, 5)] {
        for four22 in [true, false] {
            for (depth, keep) in [(Depth::Sixteen, 0xffff), (Depth::Eight, 0xff00)] {
                let planes = noise(size, four22, keep);
                let pic = on_gpu(&hand, &planes, depth);
                assert!(
                    drawn(&hand, &draw, Depth::Sixteen, &pic, size) == p010_of(&planes, size),
                    "{size:?}, 4:2:2 {four22}, from {depth:?}"
                );
            }
        }
    }
}

/// Scaled, P010 is the picture NV12 is, without the rounding to bytes: within half a step of
/// it; and the same whether the samples came as bytes or as 16 bits.
#[test]
fn p010_is_scaled_as_nv12_is() {
    let Some(hand) = open_device("p010 test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let ten = Nv12Draw::new(&hand, Depth::Sixteen);
    let eight = Nv12Draw::new(&hand, Depth::Eight);
    // Half a step of a byte, and what the GPU's arithmetic may be off by.
    const MOST: i32 = 128 + 2;
    for (from, to, four22) in [
        ((1920, 1080), (1280, 720), true),
        ((1280, 720), (1920, 1080), false),
        // Averaged: a third, and no whole ratio.
        ((1920, 1080), (640, 360), true),
        ((1920, 1080), (854, 480), false),
    ] {
        let planes = noise(from, four22, 0xff00);
        let bytes = on_gpu(&hand, &planes, Depth::Eight);
        let words = on_gpu(&hand, &planes, Depth::Sixteen);
        let p010 = drawn(&hand, &ten, Depth::Sixteen, &bytes, to);
        assert!(
            p010 == drawn(&hand, &ten, Depth::Sixteen, &words, to),
            "{from:?} to {to:?}: bytes and 16 bits differ"
        );
        let nv12 = drawn(&hand, &eight, Depth::Eight, &bytes, to);
        for (k, (a, b)) in p010.iter().zip(&nv12).enumerate() {
            assert_eq!(a.len(), b.len());
            let worst = a
                .iter()
                .zip(b)
                .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs())
                .max();
            assert!(
                worst <= Some(MOST),
                "{from:?} to {to:?}, plane {k}: {worst:?}"
            );
        }
    }
}

/// A flat 10-bit picture stays at its codes at any size: none falls to the one below, whose
/// low six bits a surface doesn't keep.
#[test]
fn a_flat_10_bit_picture_keeps_its_codes_when_scaled() {
    let Some(hand) = open_device("p010 test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let draw = Nv12Draw::new(&hand, Depth::Sixteen);
    for codes in [[64u16, 512, 511], [573, 64, 960], [940, 513, 700]] {
        let mut planes = noise((1920, 1080), true, 0);
        for (p, code) in planes.iter_mut().zip(codes) {
            p.data.fill(code << 6);
        }
        let pic = on_gpu(&hand, &planes, Depth::Sixteen);
        for to in [(1280, 720), (2560, 1440), (640, 360), (426, 240)] {
            let got = drawn(&hand, &draw, Depth::Sixteen, &pic, to);
            assert!(got[0].iter().all(|&v| v == codes[0] << 6), "{to:?}: luma");
            assert!(
                got[1]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|c| *c == [codes[1] << 6, codes[2] << 6]),
                "{to:?}: chroma"
            );
        }
    }
}

/// A 16-bit picture isn't drawn into a surface of bytes: refused, so that it goes through
/// memory as before.
#[test]
fn sixteen_bits_arent_drawn_into_bytes() {
    let Some(hand) = open_device("p010 test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let pic = on_gpu(&hand, &noise((64, 36), true, 0xffff), Depth::Sixteen);
    let out = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: nv12_size(36, 256),
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let refused = Nv12Draw::new(&hand, Depth::Eight)
        .draw(&pic, &out, (64, 36), nv12_at(36, 256))
        .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::Unsupported);
}

/// A surface for `size` from a pool of `sw` samples on the device `dev`, as an encoder's
/// pictures are.
fn surface(dev: &BufferRef, pix: F, sw: F, (w, h): Size) -> io::Result<Frame> {
    // SAFETY: a frames context made on a live device, checked, set up before it is used, and
    // held by the frame taken from it.
    unsafe {
        let frames = ff::av_hwframe_ctx_alloc(dev.0);
        if frames.is_null() {
            return Err(io::Error::other("no frames context"));
        }
        let frames = BufferRef(frames);
        let fc = &mut *((*frames.0).data as *mut ff::AVHWFramesContext);
        fc.format = pix;
        fc.sw_format = sw;
        fc.width = w as i32;
        fc.height = h as i32;
        fc.initial_pool_size = 2;
        ffi::check(ff::av_hwframe_ctx_init(frames.0), "frames pool")?;
        let hw = Frame::new()?;
        ffi::check(ff::av_hwframe_get_buffer(frames.0, hw.0, 0), "a surface")?;
        Ok(hw)
    }
}

/// `pic` drawn into `hw` (of `sw` samples) by the writer for it, and the surface's samples
/// read back by FFmpeg.
fn through(hand: &GpuHandIn, hw: &Frame, sw: F, pic: &GpuPicture, size: Size) -> io::Result<Frame> {
    GpuWriter::new(hand, hw)?.write(hw, pic, size)?;
    read_back(hw, sw, size)
}

/// What a frame's memory holds before a surface is read back into it: a row of nothing else
/// was never written.
const UNWRITTEN: u8 = 0xa5;

/// The rows of `f`'s two planes (of `sw` samples): where each starts, and its bytes.
fn rows(f: &Frame, sw: F, (w, h): Size) -> [Vec<(*mut u8, usize)>; 2] {
    let sample = if sw == F::AV_PIX_FMT_P010LE { 2 } else { 1 };
    let plane = |k: usize, samples: usize, rows: usize| -> Vec<(*mut u8, usize)> {
        let (p, stride) = f.plane(k);
        // SAFETY: rows of the plane, allocated for this size and format.
        let row = |r: usize| unsafe { p.add(r * stride) };
        (0..rows).map(|r| (row(r), samples * sample)).collect()
    };
    [plane(0, w, h), plane(1, 2 * w.div_ceil(2), h.div_ceil(2))]
}

/// How many rows of each plane still hold [`UNWRITTEN`] and nothing else.
fn rows_unwritten(f: &Frame, sw: F, size: Size) -> [usize; 2] {
    rows(f, sw, size).map(|plane| {
        let blank = |&(p, bytes): &(*mut u8, usize)| {
            // SAFETY: a row of the live frame. Volatile: the GPU may be writing it yet.
            (0..bytes).all(|x| unsafe { p.add(x).read_volatile() } == UNWRITTEN)
        };
        plane.iter().filter(|&r| blank(r)).count()
    })
}

/// The samples of the surface `hw` (of `sw` samples), read back by FFmpeg. What is tested is
/// the surface, and FFmpeg's read-back may say it is done with a plane of our frame as it was
/// before: seen on a Vulkan frame, the samples "read" being what the memory had been used for
/// last. Such a plane is waited for, then the surface read again, and what happened is printed.
fn read_back(hw: &Frame, sw: F, size: Size) -> io::Result<Frame> {
    use std::time::{Duration, Instant};
    for turn in 1..=3 {
        let down = Frame::alloc(size.0, size.1, sw)?;
        for (p, bytes) in rows(&down, sw, size).into_iter().flatten() {
            // SAFETY: a row of a new frame of ours.
            unsafe { p.write_bytes(UNWRITTEN, bytes) };
        }
        // SAFETY: two live frames of ours, `down` with buffers of the surface's size and format.
        ffi::check(
            unsafe { ff::av_hwframe_transfer_data(down.0, hw.0, 0) },
            "reading a surface back",
        )?;
        let blank = rows_unwritten(&down, sw, size);
        if blank == [0, 0] {
            return Ok(down);
        }
        let t0 = Instant::now();
        let came = idn_common::testing::wait_until(Duration::from_secs(2), || {
            rows_unwritten(&down, sw, size) == [0, 0]
        });
        let after = t0.elapsed();
        eprintln!(
            "read-back {turn}: done, FFmpeg said, with {blank:?} rows (Y, CbCr) not written; {}",
            match came {
                true => format!("written within {after:?}"),
                false => format!("still not after {after:?}"),
            }
        );
        if came {
            // (The last row may have been looked at half written.)
            std::thread::sleep(Duration::from_millis(20));
            return Ok(down);
        }
        // (Never freed: the GPU may write it yet.)
        std::mem::forget(down);
    }
    panic!("a surface read back three times: planes of the frame were never written");
}

/// How the plane `got`, rows of `width` samples, differs from `want` by `same`: how much of it
/// and where, and its samples from the first wrong one on. `None`: it doesn't.
fn differs<T: Copy + Default + PartialEq + std::fmt::LowerHex>(
    got: &[T],
    want: &[T],
    width: usize,
    same: impl Fn(T, T) -> bool,
) -> Option<String> {
    assert_eq!(got.len(), want.len(), "samples in a plane");
    let wrong: Vec<usize> = (0..got.len()).filter(|&i| !same(got[i], want[i])).collect();
    let (&first, &last) = (wrong.first()?, wrong.last()?);
    let columns = || wrong.iter().map(move |&i| i % width);
    let blank = wrong.iter().filter(|&&i| got[i] == T::default()).count();
    let some = |of: &[T]| -> Vec<String> {
        let from = of[first..].iter().take(8);
        from.map(|v| format!("{v:#x}")).collect()
    };
    Some(format!(
        "{} of {} samples differ ({blank} of them are 0), in rows {} to {} of {} and columns {} \
         to {} of {width}; from row {}, column {}: expected {:?}, got {:?}",
        wrong.len(),
        got.len(),
        first / width,
        last / width,
        got.len() / width,
        columns().min()?,
        columns().max()?,
        first / width,
        first % width,
        some(want),
        some(got),
    ))
}

/// Into the surfaces of every encoder device here (VA-API's, Vulkan's, CUDA's): an 8-bit
/// picture into NV12 as the CPU makes it; a 16-bit and an 8-bit one into P010 with the CPU's
/// 10-bit codes.
#[test]
fn both_depths_go_into_each_devices_surfaces() {
    let hand = adapter(&AdapterOpts::default()).and_then(|a| {
        let hand = open_on(&a, &wgpu::DeviceDescriptor::default())?;
        Ok((a.get_info().name, hand))
    });
    let (name, hand) = match hand {
        Ok(h) => h,
        Err(e) => {
            idn_common::testing::skip("gpu", format!("no GPU here: {e}"));
            return;
        }
    };
    let node = idn_common::switches::value("IDN_VAAPI_DEVICE")
        .unwrap_or_else(|| crate::DEFAULT_DEVICE.into());
    let size = (640, 368);
    let bytes = noise(size, true, 0xff00);
    let words = noise(size, true, 0xffff);
    for (what, pix, dev) in [
        ("VA-API", F::AV_PIX_FMT_VAAPI, ffi::vaapi_device(&node)),
        (
            "Vulkan",
            F::AV_PIX_FMT_VULKAN,
            ffi::vulkan_device(Some(&name)),
        ),
        ("CUDA", F::AV_PIX_FMT_CUDA, ffi::cuda_device()),
    ] {
        let skip = |why: String| idn_common::testing::skip("gpu-feature", why);
        let dev = match dev {
            Ok(d) => d,
            Err(e) => {
                skip(format!("{what}: {e}"));
                continue;
            }
        };
        let eight = on_gpu(&hand, &bytes, Depth::Eight);
        // 8 bits: a device whose surfaces can't be drawn into here (another GPU's, no
        // DMA-BUF) has its pictures through memory, at any depth.
        let nv12 = F::AV_PIX_FMT_NV12;
        let got = surface(&dev, pix, nv12, size).and_then(|hw| {
            assert_eq!(surface_depth(&hw).unwrap(), Depth::Eight);
            through(&hand, &hw, nv12, &eight, size)
        });
        let got = match got {
            Ok(f) => nv12_planes(&f, size),
            Err(e) => {
                skip(format!("{what}: {e}"));
                continue;
            }
        };
        let want = Frame::nv12(size.0, size.1).unwrap();
        let planes: Vec<Plane> = bytes.iter().map(Plane16::to_8bit).collect();
        to_nv12(&planes, &want);
        for (k, (a, b)) in got.iter().zip(&nv12_planes(&want, size)).enumerate() {
            // (A byte halfway between two is the driver's to round.)
            if let Some(how) = differs(a, b, size.0, |a, b| a.abs_diff(b) <= 1) {
                panic!("{what}: NV12, plane {k}: {how}");
            }
        }
        // 10 bits.
        let p010 = F::AV_PIX_FMT_P010LE;
        for (planes, depth) in [(&words, Depth::Sixteen), (&bytes, Depth::Eight)] {
            let hw = match surface(&dev, pix, p010, size) {
                Ok(hw) => hw,
                Err(e) => {
                    skip(format!("{what}, 10 bits: {e}"));
                    break;
                }
            };
            assert_eq!(surface_depth(&hw).unwrap(), Depth::Sixteen);
            let pic = on_gpu(&hand, planes, depth);
            let got = match through(&hand, &hw, p010, &pic, size) {
                Ok(f) => p010_planes(&f, size),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    skip(format!("{what}, 10 bits: {e}"));
                    break;
                }
                Err(e) => panic!("{what}, 10 bits from {depth:?}: {e}"),
            };
            for (k, (a, b)) in got.iter().zip(&p010_of(planes, size)).enumerate() {
                let codes = |a: u16, b: u16| a >> 6 == b >> 6;
                let Some(how) = differs(a, b, size.0, codes) else {
                    continue;
                };
                // (Every row was written by the read-back: what differs came from the surface.
                // Right the second time: it has the picture by now, and was read too soon. Wrong
                // again: what was put into it is.)
                let again = match read_back(&hw, p010, size) {
                    Ok(f) => differs(&p010_planes(&f, size)[k], b, size.0, codes)
                        .unwrap_or_else(|| "right".into()),
                    Err(e) => e.to_string(),
                };
                panic!("{what}: P010 from {depth:?}, plane {k}: {how}; read again: {again}");
            }
        }
    }
}
