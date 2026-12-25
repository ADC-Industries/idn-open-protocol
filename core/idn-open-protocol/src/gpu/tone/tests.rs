use super::*;
use crate::color::tests::{
    Apart, HDR_TEST_SHAPES, apart, hdr_exact_rgba, hdr_test_configs, hdr_test_picture,
};
use crate::color::{AlphaMode, Matrix, planes_to_rgba_into};

/// This machine's GPU (not a software one), or none: the tests then skip.
fn gpu() -> Option<GpuHandIn> {
    let g = open_device("tone map test", false);
    if g.is_none() {
        idn_common::testing::skip("gpu", "no GPU here");
    }
    g
}

/// `planes` in a buffer on `g` laid out as a `gpu/1` slot.
fn upload(g: &GpuHandIn, planes: &[Plane]) -> GpuPicture {
    let sizes: Vec<(u32, u32)> = planes
        .iter()
        .map(|p| (p.width as u32, p.height as u32))
        .collect();
    let (at, bytes) = slot_layout(&sizes);
    let mut data = vec![0u8; bytes as usize];
    for (p, a) in planes.iter().zip(&at) {
        for y in 0..p.height {
            let o = a.offset as usize + y * a.row_bytes as usize;
            data[o..o + p.width].copy_from_slice(&p.data[y * p.width..][..p.width]);
        }
    }
    let buffer = g.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("tone map test"),
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    g.queue.write_buffer(&buffer, 0, &data);
    GpuPicture {
        buffer: std::sync::Arc::new(buffer),
        planes: at,
    }
}

/// One picture and configuration through the GPU, the CPU and the exact sums
/// ([`hdr_exact_rgba`]): the GPU against the exact sums, and against the CPU.
fn compare(
    g: &GpuHandIn,
    t: &mut GpuToneMap,
    planes: &[Plane],
    cfg: &ColorConfig,
) -> (Apart, Apart) {
    let (w, h) = (planes[0].width, planes[0].height);
    let mut cpu = Vec::new();
    planes_to_rgba_into(planes, w, h, AlphaMode::Opaque, cfg, &mut cpu);
    let pic = upload(g, planes);
    let out = t
        .tone_map(g, &pic, w as u32, h as u32, cfg)
        .expect("tone-mapped");
    let gpu = out.read_planes(g).expect("read back").remove(0);
    assert_eq!(gpu.len(), cpu.len());
    assert!(gpu.iter().skip(3).step_by(4).all(|&a| a == 255), "opaque");
    (apart(&gpu, &hdr_exact_rgba(planes, cfg)), apart(&gpu, &cpu))
}

/// PQ and HLG pictures, 4:2:2, 4:2:0 and 4:4:4 (an odd width: the last chroma sample
/// covers the rest), BT.2020 and BT.709 primaries, limited and full range, three SDR
/// whites. The GPU computes the transfer functions where the CPU looks them up (R′ to
/// 12 bits, in 8.24): within a level of the exact sums everywhere; from the CPU's RGBA
/// by no more than the CPU's tables are from those sums and that level (worked out
/// 2026-12-08 from the CPU's arithmetic and the shader's in `f32`: at most 0.012 of
/// white in linear light, 0.07% of channels more than a level apart; with 10-bit R′ in
/// 16.16 it was 0.051 and 0.9%).
#[test]
fn the_gpu_tone_maps_as_the_cpu_does() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    for cfg in hdr_test_configs() {
        for (w, h, cw, ch) in HDR_TEST_SHAPES {
            let planes = hdr_test_picture(w, h, cw, ch);
            let (ex, cpu) = compare(&g, &mut t, &planes, &cfg);
            let what = format!(
                "{:?} {:?} limited {} white {} {w}×{h}",
                cfg.transfer, cfg.primaries, cfg.limited, cfg.sdr_white_nits
            );
            assert!(ex.levels <= 1, "{what}: {ex:?} from the exact sums");
            // The CPU's tables: R′ to 12 bits, 2 levels at most in the mid-tones,
            // more where BT.2020 → BT.709 all but cancels a channel (its levels near
            // black then further apart, 15 worked out; its light not).
            assert!(
                cpu.linear <= 0.02 && cpu.share < 0.002 && cpu.levels <= 20,
                "{what}: {cpu:?} from the CPU's"
            );
        }
    }
}

/// Planes from memory ([`GpuToneMap::tone_map_planes`]) come out as the same planes on
/// the GPU do, byte for byte: PQ and HLG, the three shapes, pictures one after another
/// (the staging and the buffers taken again, sizes changing).
#[test]
fn planes_from_memory_tone_map_as_on_the_gpu() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    for cfg in hdr_test_configs().into_iter().step_by(5) {
        for (w, h, cw, ch) in HDR_TEST_SHAPES {
            let planes = hdr_test_picture(w, h, cw, ch);
            let (w, h) = (w as u32, h as u32);
            let from_memory = t
                .tone_map_planes(&g, &planes, w, h, &cfg)
                .expect("tone-mapped from memory")
                .read_planes(&g)
                .expect("read back");
            let on_gpu = t
                .tone_map(&g, &upload(&g, &planes), w, h, &cfg)
                .expect("tone-mapped on the GPU")
                .read_planes(&g)
                .expect("read back");
            assert!(from_memory == on_gpu, "{cfg:?} {w}×{h}");
        }
    }
}

/// Not HDR, planes that don't fit their buffer, a picture larger than its planes:
/// refused, not drawn from memory outside them.
#[test]
fn what_it_cannot_take_is_refused() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let planes = hdr_test_picture(64, 16, 32, 16);
    let pic = upload(&g, &planes);
    let pq = ColorConfig {
        transfer: Transfer::Pq,
        ..Default::default()
    };
    let invalid =
        |r: io::Result<GpuPicture>| r.is_err_and(|e| e.kind() == io::ErrorKind::InvalidInput);
    assert!(invalid(t.tone_map(
        &g,
        &pic,
        64,
        16,
        &ColorConfig::default()
    )));
    assert!(invalid(t.tone_map(&g, &pic, 65, 16, &pq)));
    let mut far = pic.clone();
    far.planes[2].offset = pic.buffer.size();
    assert!(invalid(t.tone_map(&g, &far, 64, 16, &pq)));
    assert!(t.tone_map(&g, &pic, 64, 16, &pq).is_ok());
    // From memory: not HDR, a plane shorter than its size, a picture larger than its
    // planes.
    assert!(invalid(t.tone_map_planes(
        &g,
        &planes,
        64,
        16,
        &ColorConfig::default()
    )));
    let mut short = planes.clone();
    short[1].data.pop();
    assert!(invalid(t.tone_map_planes(&g, &short, 64, 16, &pq)));
    assert!(invalid(t.tone_map_planes(&g, &planes, 64, 17, &pq)));
    assert!(t.tone_map_planes(&g, &planes, 64, 16, &pq).is_ok());
}

/// `cargo test --release -p idn-open-protocol --features gpu --lib tone_map_bench --
/// --ignored --nocapture`: time per 1080p and 2160p HDR picture (4:2:2, PQ), the old
/// way (read back, tone-mapped on the CPU's pool, RGBA uploaded to a texture) against
/// the GPU's (tone-mapped there, copied into the texture), each waited for.
#[test]
#[ignore = "timing"]
fn tone_map_bench() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let cfg = ColorConfig {
        matrix: Matrix::Bt2020,
        transfer: Transfer::Pq,
        primaries: Primaries::Bt2020,
        ..Default::default()
    };
    let texture = |w: u32, h: u32| {
        g.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    };
    for (w, h) in [(1920usize, 1080usize), (3840, 2160)] {
        let planes = hdr_test_picture(w, h, w / 2, h);
        let pic = upload(&g, &planes);
        let tex = texture(w as u32, h as u32);
        let n = 30;
        let mut rgba = Vec::new();
        let cpu_once = |rgba: &mut Vec<u8>| {
            let data = pic.read_planes(&g).expect("read back");
            let planes: Vec<Plane> = data
                .into_iter()
                .zip(&pic.planes)
                .map(|(d, a)| Plane {
                    width: a.width as usize,
                    height: a.height as usize,
                    data: d,
                })
                .collect();
            planes_to_rgba_into(&planes, w, h, AlphaMode::Opaque, &cfg, rgba);
            g.queue.write_texture(
                tex.as_image_copy(),
                rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w as u32 * 4),
                    rows_per_image: Some(h as u32),
                },
                tex.size(),
            );
            let sub = g.queue.submit([]);
            wait(&g.device, sub).expect("done");
        };
        let mut gpu_once = || {
            let out = t
                .tone_map(&g, &pic, w as u32, h as u32, &cfg)
                .expect("tone-mapped");
            let mut enc = g.device.create_command_encoder(&Default::default());
            enc.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &out.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(out.planes[0].row_bytes),
                        rows_per_image: Some(h as u32),
                    },
                },
                tex.as_image_copy(),
                tex.size(),
            );
            let sub = g.queue.submit([enc.finish()]);
            wait(&g.device, sub).expect("done");
        };
        cpu_once(&mut rgba);
        gpu_once();
        let s = std::time::Instant::now();
        for _ in 0..n {
            cpu_once(&mut rgba);
        }
        let cpu = s.elapsed().as_secs_f64() * 1e3 / n as f64;
        let s = std::time::Instant::now();
        for _ in 0..n {
            gpu_once();
        }
        let gpu = s.elapsed().as_secs_f64() * 1e3 / n as f64;
        println!(
            "{w}x{h} PQ 4:2:2: read back + CPU ({} pool threads) + upload {cpu:.2} ms; on the GPU {gpu:.2} ms",
            crate::pool::threads()
        );
    }
}

/// The numbers the shader is given for a BT.2020 limited-range picture, worked out by hand
/// (no GPU needed).
#[test]
fn the_shader_is_given_the_standards_terms() {
    let plane = |offset, width| PlaneAt {
        offset,
        row_bytes: 256,
        width,
        height: 2,
    };
    let bytes = job_bytes(
        &[plane(0, 8), plane(512, 4), plane(1024, 4)],
        (8, 2),
        256,
        &ColorConfig {
            matrix: Matrix::Bt2020,
            transfer: Transfer::Hlg,
            primaries: Primaries::Bt2020,
            sdr_white_nits: 203.0,
            ..Default::default()
        },
    );
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect();
    assert_eq!(
        words[..16],
        [0, 512, 1024, 64, 256, 256, 256, 4, 8, 2, 2, 1, 2, 1, 1, 0]
    );
    let want = [
        // 1/219, the offset, Cr→R, Cb→G; Cr→G, Cb→B, the white.
        0.00456621,
        16.0,
        0.006583036,
        -0.000734612,
        -0.002550684,
        0.008399107,
        203.0,
        0.0,
        // BT.2020 → BT.709.
        3401.0 / 2048.0,
        -1204.0 / 2048.0,
        -149.0 / 2048.0,
        0.0,
        -255.0 / 2048.0,
        2320.0 / 2048.0,
        -17.0 / 2048.0,
        0.0,
        -37.0 / 2048.0,
        -206.0 / 2048.0,
        2291.0 / 2048.0,
        0.0,
    ];
    assert_eq!(words.len(), 16 + want.len());
    for (k, (w, want)) in words[16..].iter().zip(want).enumerate() {
        let got = f32::from_bits(*w);
        assert!((got - want).abs() < 1e-7, "number {k}: {got}, not {want}");
    }
}
