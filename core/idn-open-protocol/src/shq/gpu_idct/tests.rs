use super::*;
use crate::gpu::block_on;
use crate::shq::encode::{EncodeInput, EncodeOptions, encode};
use crate::shq::{Fourcc, Limits, Plane, VideoParams, decode, decode_coefficients, decode_precise};

/// A device with f64 shaders if the GPU has them; `None` (the test then skips)
/// without a GPU.
fn device() -> Option<(wgpu::Device, wgpu::Queue, wgpu::Features)> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .ok()?;
    if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        return None;
    }
    let features = adapter.features() & wgpu::Features::SHADER_F64;
    let (d, q) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("idct test"),
        required_features: features,
        ..Default::default()
    }))
    .ok()?;
    Some((d, q, features))
}

/// A camera-like 4:2:2 or 4:2:0 picture, coded.
fn coded(w: usize, h: usize, quality: u8, fourcc: Fourcc) -> (VideoParams, Vec<u8>) {
    let mut seed = 0x1234_5678u32;
    let mut noise = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed % 9) as i32 - 4
    };
    let mut plane = |pw: usize, ph: usize, base: i32| Plane {
        width: pw,
        height: ph,
        data: (0..pw * ph)
            .map(|i| {
                let (x, y) = (i % pw, i / pw);
                let v = base
                    + ((x / 37 + y / 23) % 6) as i32 * 20
                    + ((x as f32 / 9.0).sin() * 30.0) as i32
                    + noise();
                v.clamp(16, 235) as u8
            })
            .collect(),
    };
    let ch = if fourcc == Fourcc::Shq0 {
        h.div_ceil(2)
    } else {
        h
    };
    let planes = vec![
        plane(w, h, 60),
        plane(w.div_ceil(2), ch, 100),
        plane(w.div_ceil(2), ch, 120),
    ];
    let payload = encode(
        &EncodeInput {
            fourcc,
            width: w,
            height: h,
            planes: &planes,
            precise: None,
        },
        &EncodeOptions {
            quality,
            ..Default::default()
        },
    );
    let vp = VideoParams {
        fourcc: if fourcc == Fourcc::Shq0 {
            *b"SHQ0"
        } else {
            *b"SHQ2"
        },
        width: w as u32,
        height: h as u32,
        field_id: 0,
    };
    (vp, payload)
}

/// The GPU's samples against the CPU's decode: in f64 the same; in f32 at most one
/// step off, rarely.
#[test]
fn the_gpu_reconstructs_what_the_cpu_decodes() {
    let Some((device, queue, features)) = device() else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    // (Quality 0 here: the picture with flat blocks, whose values have fraction bits.)
    for (w, h, q) in [(1920usize, 1080usize, 92u8), (723, 301, 60), (723, 301, 0)] {
        let (vp, payload) = if q == 0 {
            crate::shq::tests::coded_deep(Fourcc::Shq2, w, h, false)
        } else {
            coded(w, h, q, Fourcc::Shq2)
        };
        let cpu = decode(&vp, &payload, &Limits::default()).unwrap();
        let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        // Planes one after another in the picture buffer, 4-byte aligned.
        let mut dst = [0u32; 4];
        let mut at = 0u32;
        for (pl, p) in cpu.planes.iter().enumerate() {
            dst[pl] = at;
            at += (p.data.len() as u32).div_ceil(4) * 4;
        }
        let (words, jobs) = pack(&c, 0, dst);
        let mk = |label, size: u64, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        use wgpu::BufferUsages as U;
        let coefs = mk("coefs", (words.len() * 4) as u64, U::STORAGE | U::COPY_DST);
        let pics = mk("pics", at as u64, U::STORAGE | U::COPY_SRC | U::COPY_DST);
        let back = mk("back", at as u64, U::MAP_READ | U::COPY_DST);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        queue.write_buffer(&coefs, 0, &bytes);
        let mut precisions = vec![Precision::F32];
        if features.contains(wgpu::Features::SHADER_F64) {
            precisions.push(Precision::F64);
        } else {
            eprintln!("this GPU has no f64 shaders: f32 only");
        }
        for precision in precisions {
            let recon = Recon::new(&device, precision);
            let mut enc = device.create_command_encoder(&Default::default());
            enc.clear_buffer(&pics, 0, None);
            recon.record(&device, &mut enc, &coefs, &pics, &jobs);
            enc.copy_buffer_to_buffer(&pics, 0, &back, 0, at as u64);
            queue.submit([enc.finish()]);
            back.slice(..).map_async(wgpu::MapMode::Read, |_| {});
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .unwrap();
            let (mut off, mut worst) = (0usize, 0i32);
            {
                let got = back.slice(..).get_mapped_range().unwrap();
                for (pl, p) in cpu.planes.iter().enumerate() {
                    let g = &got[dst[pl] as usize..dst[pl] as usize + p.data.len()];
                    for (a, b) in g.iter().zip(&p.data) {
                        let d = (*a as i32 - *b as i32).abs();
                        worst = worst.max(d);
                        off += usize::from(d != 0);
                    }
                }
            }
            back.unmap();
            let total: usize = cpu.planes.iter().map(|p| p.data.len()).sum();
            eprintln!(
                "{w}x{h} Q{q} {precision:?}: {off} of {total} samples differ, at most by {worst}"
            );
            match precision {
                Precision::F64 => assert_eq!(off, 0, "f64 must match the CPU"),
                Precision::F32 => {
                    assert!(worst <= 1, "f32 within one step");
                    assert!(off * 1000 < total, "f32: rarely off");
                }
            }
        }
    }
}
/// 4:2:0 (NDI's pictures above 1080p) into the switcher's 4:2:2 planes: each chroma
/// row written twice, the CPU's decode with its rows repeated (odd heights too).
#[test]
fn four_two_zero_chroma_fills_two_rows() {
    let Some((device, queue, features)) = device() else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let precision = if features.contains(wgpu::Features::SHADER_F64) {
        Precision::F64
    } else {
        Precision::F32
    };
    let recon = Recon::new(&device, precision);
    for (w, h) in [(2560usize, 1440usize), (722, 301)] {
        let (vp, payload) = coded(w, h, 92, Fourcc::Shq0);
        let cpu = decode(&vp, &payload, &Limits::default()).unwrap();
        let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        // What the switcher's CPU path makes: 4:2:2 planes, chroma rows repeated.
        let cw = w.div_ceil(2);
        let want: Vec<Vec<u8>> = cpu
            .planes
            .iter()
            .enumerate()
            .map(|(pl, p)| {
                if pl == 0 {
                    return p.data.clone();
                }
                (0..h)
                    .flat_map(|row| p.data[(row / 2) * cw..][..cw].iter().copied())
                    .collect()
            })
            .collect();
        let mut dst = [0u32; 4];
        let mut at = 0u32;
        for (pl, p) in want.iter().enumerate() {
            dst[pl] = at;
            at += (p.len() as u32).div_ceil(4) * 4;
        }
        let (words, mut jobs) = pack(&c, 0, dst);
        for j in jobs.iter_mut().skip(1) {
            *j = j.doubled(h as u32);
        }
        let mk = |label, size: u64, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        use wgpu::BufferUsages as U;
        let coefs = mk("coefs", (words.len() * 4) as u64, U::STORAGE | U::COPY_DST);
        let pics = mk("pics", at as u64, U::STORAGE | U::COPY_SRC | U::COPY_DST);
        let back = mk("back", at as u64, U::MAP_READ | U::COPY_DST);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        queue.write_buffer(&coefs, 0, &bytes);
        let mut enc = device.create_command_encoder(&Default::default());
        enc.clear_buffer(&pics, 0, None);
        recon.record(&device, &mut enc, &coefs, &pics, &jobs);
        enc.copy_buffer_to_buffer(&pics, 0, &back, 0, at as u64);
        queue.submit([enc.finish()]);
        back.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .unwrap();
        let (mut off, mut worst) = (0usize, 0u8);
        {
            let got = back.slice(..).get_mapped_range().unwrap();
            for (pl, p) in want.iter().enumerate() {
                let g = &got[dst[pl] as usize..dst[pl] as usize + p.len()];
                for (a, b) in g.iter().zip(p) {
                    worst = worst.max(a.abs_diff(*b));
                    off += usize::from(a != b);
                }
            }
        }
        back.unmap();
        let total: usize = want.iter().map(|p| p.len()).sum();
        eprintln!("{w}x{h} SHQ0 as 4:2:2 {precision:?}: {off} of {total} differ, at most {worst}");
        match precision {
            Precision::F64 => assert_eq!(off, 0),
            Precision::F32 => assert!(worst <= 1 && off * 1000 < total),
        }
    }
}

/// Samples of 16 bits, rows without padding, odd widths and flat blocks among them: the ones
/// `decode_precise` gives, the same in f64, in f32 at most one of their steps (an eighth of
/// an 8-bit one) off. 4:2:0 with its chroma rows doubled as well.
#[test]
fn sixteen_bits_are_the_cpus_fraction_bits() {
    let Some((device, queue, features)) = device() else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let mut precisions = vec![Precision::F32];
    if features.contains(wgpu::Features::SHADER_F64) {
        precisions.push(Precision::F64);
    }
    for precision in precisions {
        let recon = Recon::with_depth(&device, precision, Depth::Sixteen);
        for (fourcc, w, h, short_dc, double) in [
            (Fourcc::Shq2, 1280usize, 720usize, false, false),
            (Fourcc::Shq7, 723, 301, false, false),
            (Fourcc::Shq2, 322, 50, true, false),
            (Fourcc::Shq0, 722, 301, false, false),
            (Fourcc::Shq0, 722, 301, false, true),
        ] {
            let (vp, payload) = crate::shq::tests::coded_deep(fourcc, w, h, short_dc);
            let cpu = decode_precise(&vp, &payload, &Limits::default()).unwrap();
            let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
            let want: Vec<Vec<u16>> = cpu
                .precise
                .expect("a new-format payload")
                .into_iter()
                .enumerate()
                .map(|(pl, p)| {
                    if !double || pl == 0 {
                        return p.data;
                    }
                    (0..h)
                        .flat_map(|row| p.data[(row / 2) * p.width..][..p.width].to_vec())
                        .collect()
                })
                .collect();
            let mut dst = [0u32; 4];
            let mut at = 0u32;
            for (pl, p) in want.iter().enumerate() {
                dst[pl] = at;
                at += (2 * p.len() as u32).next_multiple_of(4);
            }
            let (words, mut jobs) = pack(&c, 0, dst);
            if double {
                for j in jobs.iter_mut().skip(1) {
                    *j = j.doubled(h as u32);
                }
            }
            let mk = |label, size: u64, usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation: false,
                })
            };
            use wgpu::BufferUsages as U;
            let coefs = mk("coefs", (words.len() * 4) as u64, U::STORAGE | U::COPY_DST);
            let pics = mk("pics", at as u64, U::STORAGE | U::COPY_SRC | U::COPY_DST);
            let back = mk("back", at as u64, U::MAP_READ | U::COPY_DST);
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            queue.write_buffer(&coefs, 0, &bytes);
            let mut enc = device.create_command_encoder(&Default::default());
            enc.clear_buffer(&pics, 0, None);
            recon.record(&device, &mut enc, &coefs, &pics, &jobs);
            enc.copy_buffer_to_buffer(&pics, 0, &back, 0, at as u64);
            queue.submit([enc.finish()]);
            back.slice(..).map_async(wgpu::MapMode::Read, |_| {});
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .unwrap();
            let (mut off, mut worst, mut total) = (0usize, 0u16, 0usize);
            {
                let got = back.slice(..).get_mapped_range().unwrap();
                for (pl, p) in want.iter().enumerate() {
                    let g = &got[dst[pl] as usize..][..2 * p.len()];
                    for (a, b) in g.as_chunks::<2>().0.iter().zip(p) {
                        let d = u16::from_le_bytes(*a).abs_diff(*b);
                        worst = worst.max(d);
                        off += usize::from(d != 0);
                    }
                    total += p.len();
                }
            }
            eprintln!(
                "{w}x{h} {fourcc:?} in 16 bits, {precision:?}: {off} of {total} samples differ, \
                 at most by {worst}"
            );
            match precision {
                Precision::F64 => assert_eq!(off, 0, "f64 must match the CPU"),
                Precision::F32 => {
                    assert!(worst <= 32, "f32 within one step of 3 fraction bits");
                    assert!(off * 50 < total, "f32: rarely off");
                }
            }
        }
    }
}

/// The test switch lowers the limit, never raises it; what isn't a number is passed over.
#[test]
fn the_most_bytes_are_the_devices_or_the_switchs() {
    assert_eq!(at_most(1 << 30, None), 1 << 30);
    assert_eq!(at_most(1 << 30, Some(" 64 ")), 64 << 20);
    assert_eq!(at_most(1 << 30, Some("4096")), 1 << 30);
    assert_eq!(at_most(1 << 30, Some("lots")), 1 << 30);
    assert_eq!(at_most(1 << 30, Some("18446744073709551615")), 1 << 30);
}
